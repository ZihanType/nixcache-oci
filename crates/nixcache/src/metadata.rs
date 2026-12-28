//! 短期元数据权限和 GHCR 包权限相互独立。错误不得包含令牌、URL、输入或服务响应。
use std::time::Duration;

use nixcache_core::{
    StoreHash,
    backup::{BackupPage, BackupRequest},
    gc::{GcOperation, GcRequest, InventoryRequest, VERSION_BATCH, Version},
    metadata::{
        MaintenanceIdentity, RecoveredOperation, RecoveredRequest, RepairReport, RepairRequest,
        Route, SnapshotRetry,
    },
};
use nixcache_ghcr::operations::worker;
use reqwest::{Client, Response, Url, redirect::Policy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{from_slice, to_vec};
use thiserror::Error;

use self::MetadataError::*;
use crate::env::Env;

#[derive(Clone, Copy, Debug, Error)]
pub enum MetadataError {
    #[error("元数据访问配置无效")]
    Configuration,
    #[error("元数据身份被拒绝")]
    Unauthorized,
    #[error("产物内容冲突，本轮发布失败")]
    Conflict,
    #[error("元数据服务不可用")]
    Unavailable,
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
