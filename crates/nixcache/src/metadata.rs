//! 短期元数据权限和 GHCR 包权限相互独立。错误不得包含令牌、URL、输入或服务响应。
use std::{env, fs, path::Path, time::Duration};

use nixcache_core::{
    IndexEntry, NarDigest, StoreHash,
    metadata::{
        BuildIdentity, ConflictDiagnostic, IndexPage, IndexRequest, LookupRequest,
        OfficialEvidence, OfficialRequest, PrepareRequest, ProductionIndex, PublicationState,
        PublishRequest, Published,
    },
};
use nixcache_ghcr::canonical_repository;
use reqwest::{Client, Response, Url, redirect::Policy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{from_slice, to_vec};
use thiserror::Error;
use tokio::time::sleep;

use self::MetadataError::*;
use crate::env::Env;

#[derive(Debug, Error)]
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

pub struct MetadataClient {
    client: Client,
    service: Url,
    identity: BuildIdentity,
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

impl MetadataClient {
    /// 只要请求了元数据服务，即使参数为空或缺失也不允许退回其他索引。
    pub fn configured() -> bool {
        env::var_os("NIXCACHE_METADATA_URL").is_some()
            || env::var_os("NIXCACHE_INPUT_ID_FILE").is_some()
    }

    pub fn from_actions(input_id_file: &Path) -> Result<Self, MetadataError> {
        let input = fs::read(input_id_file).map_err(|_| Configuration)?;
        let service = endpoint("NIXCACHE_METADATA_URL")?;
        if input.is_empty() || service.path() != "/" || service.query().is_some() {
            return Err(Configuration);
        }
        Ok(Self {
            client: Client::builder()
                .redirect(Policy::none())
                // 单次身份签发或元数据读取最多等待半分钟，防止构建无限等待。
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|_| Unavailable)?,
            service,
            identity: BuildIdentity {
                repo: canonical_repository(&setting("NIXCACHE_REPO")?)
                    .map_err(|_| Configuration)?,
                run_id: setting("GITHUB_RUN_ID")?,
                run_attempt: setting("GITHUB_RUN_ATTEMPT")?,
                input_hash: BuildIdentity::input_hash(&input),
                source_ref: Env::get("NIXCACHE_SOURCE_REF"),
            },
        })
    }

    async fn token(&self, purpose: &str) -> Result<String, MetadataError> {
        #[derive(Deserialize)]
        struct Token {
            value: String,
        }
        let mut issuer = endpoint("ACTIONS_ID_TOKEN_REQUEST_URL")?;
        let origin = self.service.origin().ascii_serialization();
        issuer
            .query_pairs_mut()
            .append_pair("audience", &self.identity.audience(&origin, purpose));
        let response = self
            .client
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

    pub(crate) fn identity(&self) -> &BuildIdentity {
        &self.identity
    }

    async fn call<T: DeserializeOwned>(
        &self,
        route: &str,
        purpose: &str,
        payload: &impl Serialize,
    ) -> Result<T, MetadataError> {
        self.authorized(route, &self.token(purpose).await?, payload)
            .await
    }

    async fn authorized<T: DeserializeOwned>(
        &self,
        route: &str,
        token: &str,
        payload: &impl Serialize,
    ) -> Result<T, MetadataError> {
        let response = self
            .client
            .post(self.service.join(route).map_err(|_| Configuration)?)
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .body(to_vec(payload).map_err(|_| Configuration)?)
            .send()
            .await
            .map_err(|_| Unavailable)?;
        // 202 只代表发布服务已接收等待中的产物，不允许读取端据此误判缺包。
        if response.status().as_u16() == 202
            && matches!(route, "/v1/publish" | "/v1/prepare" | "/v1/official")
        {
            return from_slice(&response.bytes().await.map_err(|_| Unavailable)?)
                .map_err(|_| Unavailable);
        }
        decode(response).await
    }

    pub async fn index(&self) -> Result<ProductionIndex, MetadataError> {
        let token = self.token("read").await?;
        let mut entries = Vec::new();
        let mut query = IndexRequest {
            identity: self.identity.clone(),
            after: None,
            limit: None,
        };
        loop {
            let page: IndexPage = self.authorized("/v1/index", &token, &query).await?;
            if page.next.is_some() && page.entries.is_empty() {
                return Err(Unavailable);
            }
            let mut previous = query.after;
            for entry in page.entries {
                let hash = entry.store_hash().ok_or(Unavailable)?;
                if previous.as_ref().is_some_and(|prior| prior >= &hash) {
                    return Err(Unavailable);
                }
                previous = Some(hash);
                entries.push(entry);
            }
            let Some(next) = page.next else {
                return Ok(ProductionIndex { entries });
            };
            if previous.as_ref() != Some(&next) {
                return Err(Unavailable);
            }
            query.after = Some(next);
        }
    }

    pub async fn lookup(&self, store_hash: StoreHash) -> Result<Option<Published>, MetadataError> {
        self.call(
            "/v1/lookup",
            "read",
            &LookupRequest {
                identity: self.identity.clone(),
                store_hash,
            },
        )
        .await
    }

    pub(crate) async fn prepare(
        &self,
        store_hash: StoreHash,
        fingerprint: &str,
        public_key: &str,
    ) -> Result<PublicationState, MetadataError> {
        self.call(
            "/v1/prepare",
            "publish",
            &PrepareRequest {
                identity: self.identity.clone(),
                store_hash,
                fingerprint: fingerprint.to_owned(),
                public_key: public_key.to_owned(),
            },
        )
        .await
    }

    /// 全部作业收尾或整轮取消时封存授权。关闭后仍可查询生产索引和冲突诊断。
    pub async fn close_round(&self) -> Result<(), MetadataError> {
        self.call("/v1/publish-close", "close", &self.identity)
            .await
    }

    pub async fn conflicts(&self) -> Result<Vec<ConflictDiagnostic>, MetadataError> {
        self.call("/v1/publish-status", "publish", &self.identity)
            .await
    }

    pub(crate) async fn official(
        &self,
        evidence: OfficialEvidence,
        fingerprint: String,
    ) -> Result<PublicationState, MetadataError> {
        self.call(
            "/v1/official",
            "publish",
            &OfficialRequest {
                identity: self.identity.clone(),
                fingerprint,
                evidence,
            },
        )
        .await
    }

    pub(crate) async fn publish(
        &self,
        entry: IndexEntry,
        manifest_digest: NarDigest,
    ) -> Result<PublicationState, MetadataError> {
        let request = PublishRequest {
            identity: self.identity.clone(),
            entry,
            manifest_digest,
        };
        // 只重交同一份元数据，不重复导出归档。沿用代理网络重试的首次 250 ms 退避。
        match self.call("/v1/publish", "publish", &request).await {
            Err(Unavailable) => {
                sleep(Duration::from_millis(250)).await;
                self.call("/v1/publish", "publish", &request).await
            }
            result => result,
        }
    }
}
