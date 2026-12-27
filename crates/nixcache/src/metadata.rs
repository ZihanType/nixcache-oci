//! 短期元数据权限和 GHCR 包权限相互独立。错误不得包含令牌、URL、输入或服务响应。
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use nixcache_core::{
    IndexEntry, NarDigest, StoreHash,
    backup::{BackupPage, BackupRequest},
    gc::{GcOperation, GcRequest, InventoryRequest, VERSION_BATCH, Version},
    metadata::{
        BatchItem, BuildIdentity, ChangesPage, ChangesRequest, ConflictDiagnostic, IndexPage,
        IndexRequest, LookupRequest, MaintenanceIdentity, Official, OfficialEvidence, Prepare,
        ProductionIndex, ProofRequest, PublicationState, Published, Reader, RecoveredOperation,
        RecoveredRequest, RenewRequest, RepairReport, RepairRequest, Restore, Route, Single,
        SnapshotRequest, SnapshotRetry, Upload,
    },
};
use nixcache_ghcr::{canonical_repository, operations::worker};
use reqwest::{Client, Response, Url, redirect::Policy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{from_slice, to_vec};
use thiserror::Error;
use tokio::{sync::Mutex, time::sleep};
use zeroize::Zeroizing;

mod batch;

pub(crate) use batch::{CAPTURE_WINDOW, PUBLICATION_WINDOW, REUSE_WINDOW};

use self::{MetadataError::*, batch::Queue};
use crate::env::Env;

#[derive(Clone, Copy, Debug, Error)]
pub enum MetadataError {
    #[error("复用依据已变化，需单独复核")]
    Recheck,
    #[error("元数据访问配置无效")]
    Configuration,
    #[error("元数据身份被拒绝")]
    Unauthorized,
    #[error("产物内容冲突，本轮发布失败")]
    Conflict,
    #[error("元数据服务不可用")]
    Unavailable,
}

#[derive(Clone)]
pub struct MetadataClient {
    client: Client,
    service: Url,
    identity: BuildIdentity,
    tokens: Arc<Tokens>,
    queue: Option<Queue>,
}

// 只在这份不可变构建身份内复用，读写分别续签，发布端的阻塞不会占用读端的锁。
#[derive(Default)]
struct Tokens {
    read: Mutex<Option<Bearer>>,
    publish: Mutex<Option<Bearer>>,
}

struct Bearer {
    value: Zeroizing<String>,
    exp: u64,
}

// 客户端只取过期时间决定何时重新签发，权限、身份与签名每次请求仍由 Worker 核验。
fn expiration(value: &str) -> Option<u64> {
    #[derive(Deserialize)]
    struct Lifetime {
        exp: u64,
    }
    let payload = URL_SAFE_NO_PAD.decode(value.split('.').nth(1)?).ok()?;
    Some(from_slice::<Lifetime>(&payload).ok()?.exp)
}

fn setting(name: &str) -> Result<String, MetadataError> {
    Env::get(name).ok_or(Configuration)
}

fn endpoint(name: &str) -> Result<Url, MetadataError> {
    let url = Url::parse(&setting(name)?).map_err(|_| Configuration)?;
    let local = url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if (url.scheme() != "https" && !local)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Configuration);
    }
    Ok(url)
}

async fn decode<T: DeserializeOwned>(response: Response) -> Result<T, MetadataError> {
    match response.status().as_u16() {
        200 => {
            let body = response.bytes().await.map_err(|_| Unavailable)?;
            from_slice(&body).map_err(|_| Unavailable)
        }
        401 | 403 => Err(Unauthorized),
        409 => Err(Conflict),
        _ => Err(Unavailable),
    }
}

fn http_client() -> Result<Client, MetadataError> {
    Client::builder()
        .redirect(Policy::none())
        // 单次身份签发或元数据读取最多等待半分钟，防止构建无限等待。
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| Unavailable)
}

async fn actions_token(client: &Client, audience: &str) -> Result<String, MetadataError> {
    #[derive(Deserialize)]
    struct Token {
        value: String,
    }
    let mut issuer = endpoint("ACTIONS_ID_TOKEN_REQUEST_URL")?;
    issuer.query_pairs_mut().append_pair("audience", audience);
    let response = client
        .get(issuer)
        .bearer_auth(setting("ACTIONS_ID_TOKEN_REQUEST_TOKEN")?)
        .send()
        .await
        .map_err(|_| Unavailable)?;
    let token: Token = decode(response).await?;
    if token.value.is_empty() {
        return Err(Unauthorized);
    }
    Ok(token.value)
}

fn service_root() -> Result<Url, MetadataError> {
    let service = endpoint("NIXCACHE_METADATA_URL")?;
    if service.path() != "/" || service.query().is_some() {
        return Err(Configuration);
    }
    Ok(service)
}

pub(crate) struct MaintenanceClient {
    client: Client,
    service: Url,
    identity: MaintenanceIdentity,
}

impl MaintenanceClient {
    pub(crate) fn new(repo: &str) -> Result<Self, MetadataError> {
        let service = service_root()?;
        Ok(Self {
            client: http_client()?,
            service,
            identity: MaintenanceIdentity {
                repo: repo.to_owned(),
                run_id: setting("GITHUB_RUN_ID")?,
                run_attempt: setting("GITHUB_RUN_ATTEMPT")?,
            },
        })
    }

    pub(crate) async fn repair(&self, report: RepairReport) -> Result<bool, MetadataError> {
        let request = RepairRequest {
            identity: self.identity.clone(),
            report,
        };
        self.repair_request(Route::Repair, &request).await
    }

    pub(crate) async fn retries(&self) -> Result<Vec<SnapshotRetry>, MetadataError> {
        self.repair_request(Route::Retries, &self.identity).await
    }

    pub(crate) async fn recovered<T: DeserializeOwned>(
        &self,
        operation: RecoveredOperation,
    ) -> Result<T, MetadataError> {
        self.repair_request(
            Route::RepairRecovered,
            &RecoveredRequest {
                identity: self.identity.clone(),
                operation,
            },
        )
        .await
    }

    async fn repair_request<T: DeserializeOwned>(
        &self,
        route: Route,
        request: &impl Serialize,
    ) -> Result<T, MetadataError> {
        let origin = self.service.origin().ascii_serialization();
        let encoded = to_vec(request).map_err(|_| Configuration)?;
        let token =
            actions_token(&self.client, &RepairRequest::audience(&origin, &encoded)).await?;
        authorized(&self.client, &self.service, route, &token, request).await
    }

    pub(crate) async fn backup(
        &self,
        after: Option<StoreHash>,
    ) -> Result<BackupPage, MetadataError> {
        let origin = self.service.origin().ascii_serialization();
        let token = actions_token(
            &self.client,
            &self
                .identity
                .audience(&origin, Route::Backup.purpose().ok_or(Configuration)?),
        )
        .await?;
        authorized(
            &self.client,
            &self.service,
            Route::Backup,
            &token,
            &BackupRequest {
                identity: self.identity.clone(),
                after,
            },
        )
        .await
    }

    pub(crate) async fn inventory(&self) -> Result<Vec<Version>, MetadataError> {
        let origin = self.service.origin().ascii_serialization();
        let token = actions_token(
            &self.client,
            &self
                .identity
                .audience(&origin, Route::Inventory.purpose().ok_or(Configuration)?),
        )
        .await?;
        let mut request = InventoryRequest {
            identity: self.identity.clone(),
            after: None,
        };
        let mut active = Vec::new();
        loop {
            let page: Vec<Version> = authorized(
                &self.client,
                &self.service,
                Route::Inventory,
                &token,
                &request,
            )
            .await?;
            let done = page.len() < VERSION_BATCH;
            for row in page {
                if request
                    .after
                    .as_ref()
                    .is_some_and(|prev| *prev >= row.digest)
                    || row.compressed_size == 0
                {
                    return Err(Unavailable);
                }
                request.after = Some(row.digest.clone());
                active.push(row);
            }
            if done {
                return Ok(active);
            }
        }
    }

    pub(crate) async fn gc<T: DeserializeOwned>(
        &self,
        operation: GcOperation,
    ) -> Result<T, MetadataError> {
        let origin = self.service.origin().ascii_serialization();
        let token = actions_token(
            &self.client,
            &self
                .identity
                .audience(&origin, Route::Gc.purpose().ok_or(Configuration)?),
        )
        .await?;
        authorized(
            &self.client,
            &self.service,
            Route::Gc,
            &token,
            &GcRequest {
                identity: self.identity.clone(),
                operation,
            },
        )
        .await
    }
}

impl MetadataClient {
    pub fn from_actions(input_id_file: &Path) -> Result<Self, MetadataError> {
        let input = fs::read(input_id_file).map_err(|_| Configuration)?;
        Self::from_input(&input, Env::get("NIXCACHE_SOURCE_REF"))
    }

    pub(crate) fn from_input(
        input: &[u8],
        source_ref: Option<String>,
    ) -> Result<Self, MetadataError> {
        let service = service_root()?;
        if input.is_empty() {
            return Err(Configuration);
        }
        Ok(Self {
            client: http_client()?,
            service,
            tokens: Arc::default(),
            queue: None,
            identity: BuildIdentity {
                repo: canonical_repository(&setting("NIXCACHE_REPO")?)
                    .map_err(|_| Configuration)?,
                run_id: setting("GITHUB_RUN_ID")?,
                run_attempt: setting("GITHUB_RUN_ATTEMPT")?,
                input_hash: BuildIdentity::input_hash(input),
                source_ref,
            },
        })
    }

    pub(crate) fn batched(mut self) -> Self {
        self.queue = Some(Queue::start(self.clone()));
        self
    }

    pub(crate) fn begin_capture(&mut self) {
        if let Some(mut queue) = self.queue.take() {
            queue.capture(self.clone());
            self.queue = Some(queue);
        }
    }

    async fn token(&self, purpose: &str) -> Result<String, MetadataError> {
        let mut slot = match purpose {
            "read" => self.tokens.read.lock().await,
            "publish" => self.tokens.publish.lock().await,
            _ => return self.issue(purpose).await,
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Unavailable)?
            .as_secs();
        // 为在途请求至少保留一个完整的元数据超时窗口。
        if let Some(token) = slot.as_ref()
            && token.exp > now + 30
        {
            return Ok(token.value.to_string());
        }
        let value = self.issue(purpose).await?;
        *slot = expiration(&value).map(|exp| Bearer {
            value: Zeroizing::new(value.clone()),
            exp,
        });
        Ok(value)
    }

    async fn issue(&self, purpose: &str) -> Result<String, MetadataError> {
        let origin = self.service.origin().ascii_serialization();
        actions_token(&self.client, &self.identity.audience(&origin, purpose)).await
    }

    pub(crate) fn identity(&self) -> &BuildIdentity {
        &self.identity
    }

    async fn call<T: DeserializeOwned>(
        &self,
        route: Route,
        payload: &impl Serialize,
    ) -> Result<T, MetadataError> {
        let submit = async |retry| {
            let token = self.token(route.purpose().ok_or(Configuration)?).await?;
            attempt(&self.client, &self.service, route, &token, payload, retry).await
        };
        // 仅重放已保证幂等的原请求。沿用首次 250 ms 退避，不重复导出归档或重算续期集合。
        match submit(false).await {
            Err(Unavailable)
                if matches!(
                    route,
                    Route::Publish
                        | Route::Batch
                        | Route::Proofs
                        | Route::Reuse
                        | Route::Prepare
                        | Route::Close
                        | Route::Cancel
                        | Route::Renew
                ) =>
            {
                sleep(Duration::from_millis(250)).await;
                submit(true).await
            }
            result => result,
        }
    }

    pub async fn index(&self) -> Result<ProductionIndex, MetadataError> {
        ReadClient::Actions(self.clone()).index().await
    }

    pub(crate) async fn closed_index(&self) -> Result<ProductionIndex, MetadataError> {
        // 关轮后不再追加发布。用 32 个字符的 Nix Base32 排序前半区的最大键并行翻页，
        // 缩短续期前的串行等待，每轮至多额外读取一页，不提高单页内存上限。
        let boundary =
            StoreHash::parse("gzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").map_err(|_| Configuration)?;
        ReadClient::Actions(self.clone())
            .load_index(Some(boundary))
            .await
    }

    pub async fn lookup(&self, store_hash: StoreHash) -> Result<Option<Published>, MetadataError> {
        ReadClient::Actions(self.clone()).lookup(store_hash).await
    }

    pub(crate) async fn proofs(
        &self,
        hashes: &[StoreHash],
    ) -> Result<Vec<OfficialEvidence>, MetadataError> {
        let request = ProofRequest {
            identity: self.identity.clone(),
            hashes: hashes.to_vec(),
        };
        self.call(Route::Proofs, &request).await
    }

    pub(crate) async fn prepare(
        &self,
        store_hash: StoreHash,
        fingerprint: &str,
        public_key: &str,
    ) -> Result<PublicationState, MetadataError> {
        let prepare = || Prepare {
            store_hash: store_hash.clone(),
            fingerprint: fingerprint.to_owned(),
            public_key: public_key.to_owned(),
        };
        if let Some(queue) = &self.queue {
            match queue.reuse.send(prepare()).await {
                Err(Recheck) => {}
                result => return result,
            }
        }
        let item = prepare();
        let identity = self.identity.clone();
        self.call(Route::Prepare, &Single { identity, item }).await
    }

    /// 全部作业收尾或整轮取消时封存授权。关闭后仍可查询生产索引和冲突诊断。
    pub async fn close_round(&self, cancel: bool) -> Result<i64, MetadataError> {
        let route = if cancel { Route::Cancel } else { Route::Close };
        self.call(route, &self.identity).await
    }

    /// 沿用旧回执前按平台核实原登记，避免把其他平台或新轮次的证明用于该回执。
    pub(crate) async fn registered(
        &self,
        attempt: u64,
        paths: BTreeSet<StoreHash>,
    ) -> Result<bool, MetadataError> {
        self.call(
            Route::Registered,
            &RenewRequest {
                identity: self.identity.clone(),
                carried: BTreeMap::from([(attempt, paths)]),
            },
        )
        .await
    }

    pub(crate) async fn renew(
        &self,
        carried: BTreeMap<u64, BTreeSet<StoreHash>>,
    ) -> Result<i64, MetadataError> {
        self.call(
            Route::Renew,
            &RenewRequest {
                identity: self.identity.clone(),
                carried,
            },
        )
        .await
    }

    pub(crate) async fn snapshot(
        &self,
        round: u64,
        renewed_at: i64,
        digest: String,
        freeze: bool,
    ) -> Result<i64, MetadataError> {
        let request = SnapshotRequest {
            identity: self.identity.clone(),
            round,
            renewed_at,
            digest,
        };
        if freeze {
            match self.call(Route::Freeze, &request).await {
                // 冻结响应丢失时只按相同摘要查证，不能重新选级别或重置窗口。
                Err(Unavailable) => (),
                result => return result,
            }
        }
        self.call(Route::Verify, &request).await
    }

    pub(crate) async fn conflicts(&self) -> Result<Vec<ConflictDiagnostic>, MetadataError> {
        self.call(Route::Status, &self.identity).await
    }

    pub(crate) async fn official(
        &self,
        evidence: OfficialEvidence,
        fingerprint: String,
    ) -> Result<PublicationState, MetadataError> {
        self.submit(BatchItem::Official(Official {
            evidence,
            fingerprint,
        }))
        .await
    }

    pub(crate) async fn publish(
        &self,
        entry: IndexEntry,
        manifest_digest: NarDigest,
        restore: Option<Restore>,
    ) -> Result<PublicationState, MetadataError> {
        self.submit(BatchItem::Private(Upload {
            entry: Box::new(entry),
            manifest_digest,
            restore,
        }))
        .await
    }

    async fn submit(&self, item: BatchItem) -> Result<PublicationState, MetadataError> {
        if let Some(queue) = &self.queue {
            return queue.publish.send(item).await;
        }
        let identity = self.identity.clone();
        match item {
            BatchItem::Official(item) => {
                self.call(Route::Official, &Single { identity, item }).await
            }
            BatchItem::Private(item) => self.call(Route::Publish, &Single { identity, item }).await,
        }
    }
}

pub(crate) async fn recover<T: DeserializeOwned>(
    proof: &str,
    operation: &impl Serialize,
) -> Result<T, MetadataError> {
    let service = service_root()?;
    authorized(&http_client()?, &service, Route::Recover, proof, operation).await
}

async fn authorized<T: DeserializeOwned>(
    client: &Client,
    service: &Url,
    route: Route,
    token: &str,
    payload: &impl Serialize,
) -> Result<T, MetadataError> {
    attempt(client, service, route, token, payload, false).await
}

// 只在明确重发原请求时单列重试成本，同一路由的并行操作不能据时间或顺序猜测。
async fn attempt<T: DeserializeOwned>(
    client: &Client,
    service: &Url,
    route: Route,
    token: &str,
    payload: &impl Serialize,
    retry: bool,
) -> Result<T, MetadataError> {
    let request = client
        .post(service.join(route.into()).map_err(|_| Configuration)?)
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .body(to_vec(payload).map_err(|_| Configuration)?);
    let response = worker(request, route, retry)
        .await
        .map_err(|_| Unavailable)?;
    // 202 只代表发布服务已接收等待中的产物，不允许读取端据此误判缺包。
    if response.status().as_u16() == 202 && route.accepts_pending() {
        return from_slice(&response.bytes().await.map_err(|_| Unavailable)?)
            .map_err(|_| Unavailable);
    }
    decode(response).await
}

/// 设备只能取得只读接口。发布和签发 OIDC 的方法只属于 Actions 客户端。
pub(crate) enum ReadClient {
    Actions(MetadataClient),
    Device {
        client: Client,
        service: Url,
        repo: String,
        token: Zeroizing<String>,
    },
}

impl ReadClient {
    pub(crate) fn device(repo: &str, token: Zeroizing<String>) -> Result<Self, MetadataError> {
        let service = service_root()?;
        Ok(Self::Device {
            client: http_client()?,
            service,
            repo: repo.to_string(),
            token,
        })
    }

    async fn access(&self) -> Result<(&Client, &Url, Zeroizing<String>), MetadataError> {
        match self {
            Self::Actions(ci) => Ok((
                &ci.client,
                &ci.service,
                Zeroizing::new(ci.token("read").await?),
            )),
            Self::Device {
                client,
                service,
                token,
                ..
            } => Ok((client, service, token.clone())),
        }
    }

    fn reader(&self) -> Reader {
        match self {
            Self::Actions(ci) => Reader::Actions(ci.identity.clone()),
            Self::Device { repo, .. } => Reader::Device { repo: repo.clone() },
        }
    }

    pub(crate) async fn index(&self) -> Result<ProductionIndex, MetadataError> {
        self.load_index(None).await
    }

    async fn load_index(
        &self,
        boundary: Option<StoreHash>,
    ) -> Result<ProductionIndex, MetadataError> {
        let (client, service, token) = self.access().await?;
        let page = async |after: Option<StoreHash>| {
            let query = IndexRequest {
                identity: self.reader(),
                after,
                limit: None,
            };
            let page: IndexPage = authorized(client, service, Route::Index, &token, &query).await?;
            let mut previous = query.after;
            for entry in &page.entries {
                let hash = entry.store_hash().ok_or(Unavailable)?;
                if previous.as_ref().is_some_and(|prior| prior >= &hash) {
                    return Err(Unavailable);
                }
                previous = Some(hash);
            }
            if page.next.is_some() && (page.entries.is_empty() || page.next != previous) {
                return Err(Unavailable);
            }
            Ok(page)
        };
        // 首页取得同步起点和公钥。构建代理、设备及单页索引沿用原有的顺序游标。
        let first = page(None).await?;
        let mut index = ProductionIndex {
            cursor: first.cursor.ok_or(Unavailable)?,
            public_key: first.public_key,
            entries: first.entries,
        };
        let Some(after) = first.next else {
            return Ok(index);
        };
        // 两路由同一任务轮询。单路失败后不再翻页，但已发送的请求仍须收完响应并计量。
        let stopped = AtomicBool::new(false);
        let scan = async |mut after: StoreHash, through: Option<&StoreHash>| {
            let mut entries = Vec::new();
            loop {
                let current = page(Some(after))
                    .await
                    .and_then(|current| {
                        if current.public_key == index.public_key {
                            Ok(current)
                        } else {
                            Err(Unavailable)
                        }
                    })
                    .inspect_err(|_| stopped.store(true, Relaxed))?;
                if stopped.load(Relaxed) {
                    return Ok((entries, false));
                }
                entries.extend(current.entries);
                let Some(next) = current.next else {
                    return Ok((entries, true));
                };
                if through.is_some_and(|end| &next >= end) {
                    return Ok((entries, false));
                }
                after = next;
            }
        };
        if let Some(mid) = boundary
            && after < mid
        {
            let (left, right) = tokio::join!(scan(after, Some(&mid)), scan(mid.clone(), None));
            let (mut lower, complete) = left?;
            let (upper, _) = right?;
            // 下半区最后一页可越过分界。两路都读到的条目必须逐项一致，末页也必须一致。
            let split = lower.partition_point(|entry| entry.store_hash().is_some_and(|h| h <= mid));
            let overlap = &lower[split..];
            if !upper.starts_with(overlap) || (complete && overlap.len() != upper.len()) {
                return Err(Unavailable);
            }
            lower.truncate(split);
            index.entries.extend(lower);
            index.entries.extend(upper);
        } else {
            index.entries.extend(scan(after, None).await?.0);
        }
        Ok(index)
    }

    pub(crate) async fn changes(&self, after: u64) -> Result<ChangesPage, MetadataError> {
        let (client, service, token) = self.access().await?;
        authorized(
            client,
            service,
            Route::Changes,
            &token,
            &ChangesRequest {
                identity: self.reader(),
                after,
            },
        )
        .await
    }

    pub(crate) async fn lookup(
        &self,
        store_hash: StoreHash,
    ) -> Result<Option<Published>, MetadataError> {
        let (client, service, token) = self.access().await?;
        authorized(
            client,
            service,
            Route::Lookup,
            &token,
            &LookupRequest {
                identity: self.reader(),
                store_hash,
            },
        )
        .await
    }
}
