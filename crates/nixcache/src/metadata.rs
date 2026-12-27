//! 短期元数据权限和 GHCR 包权限相互独立。错误不得包含令牌、URL、输入或服务响应。
use std::{fs, path::Path, time::Duration};

use nixcache_core::metadata::{BuildIdentity, ProductionIndex};
use nixcache_ghcr::canonical_repository;
use reqwest::{Client, Response, Url, redirect::Policy};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{from_slice, to_vec};
use thiserror::Error;

use self::MetadataError::*;
use crate::env::Env;

#[derive(Debug, Error)]
pub enum MetadataError {
    #[error("元数据访问配置无效")]
    Configuration,
    #[error("元数据身份被拒绝")]
    Unauthorized,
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
        _ => Err(Unavailable),
    }
}

impl MetadataClient {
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

    pub async fn index(&self) -> Result<ProductionIndex, MetadataError> {
        let response = self
            .client
            .post(self.service.join("/v1/index").map_err(|_| Configuration)?)
            .bearer_auth(self.token("read").await?)
            .header("Content-Type", "application/json")
            .body(to_vec(&self.identity).map_err(|_| Configuration)?)
            .send()
            .await
            .map_err(|_| Unavailable)?;
        decode(response).await
    }
}
