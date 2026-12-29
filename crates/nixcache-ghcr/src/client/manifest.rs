use crate::error::{DescriptorError, PaginationError};
use std::str::from_utf8;

use bytes::Bytes;
use http::{HeaderValue, StatusCode};
use nixcache_core::json::{from_slice, from_str};
use serde::{Deserialize, Deserializer};
use tracing::info;

use super::{
    OciClient, ReadOperation as Read, WriteOperation as Write,
    endpoint::{manifest_url, tags_url, with_last_cursor},
    retention::{ManagedKind, artifact_manifest},
};
use crate::{
    DescriptorMediaType as Media,
    auth::{RegistryCredentials, parse_www_authenticate},
    backend::GHCR_HOST,
    error::{OciError, TokenError},
    integrity::{ContentDigest, verify_buffered_body},
    manifest::{
        EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE, INITIAL_MARKER, OCI_IMAGE_MANIFEST_MEDIA_TYPE,
        OciArtifactManifest,
    },
    transport::{OciTransport, parse_content_length},
};

pub const SCHEDULING: &str = "nixcache-scheduling";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedOciArtifact {
    pub manifest: OciArtifactManifest,
    pub digest: String,
}

#[derive(Deserialize)]
struct OciTagsListResponse {
    #[serde(deserialize_with = "deserialize_nullable_tags")]
    tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagList {
    pub tags: Vec<String>,
    pub pages_fetched: usize,
}

fn deserialize_nullable_tags<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}

/// Manifest 和 Tag 领域客户端。
pub struct ManifestClient<'a, T: OciTransport> {
    client: &'a OciClient<T>,
}

impl<'a, T: OciTransport + Clone> ManifestClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    pub async fn get_with_digest(&self, tag: &str) -> Result<Option<(String, String)>, OciError> {
        self.get_with_expected_size(tag, None).await
    }

    /// descriptor-aware manifest GET，用于校验 image index 中声明的 manifest size。
    pub async fn get_with_digest_and_size(
        &self,
        reference: &str,
        expected_size: u64,
    ) -> Result<Option<(String, String)>, OciError> {
        self.get_with_expected_size(reference, Some(expected_size))
            .await
    }

    async fn get_with_expected_size(
        &self,
        tag: &str,
        expected_size: Option<u64>,
    ) -> Result<Option<(String, String)>, OciError> {
        if let Some(expected_size) = expected_size
            && expected_size > self.client.limits().max_manifest_bytes()
        {
            return Err(OciError::SizeLimitExceeded {
                target: tag.to_string(),
                limit: self.client.limits().max_manifest_bytes(),
                actual: expected_size,
            });
        }
        let _permit = self.client.acquire_buffered_read().await;
        let url = manifest_url(self.client.endpoint(), self.client.repo(), tag);
        let request_digest = tag
            .starts_with("sha256:")
            .then(|| ContentDigest::parse(tag))
            .transpose()?;
        // 可变 tag 必须实时读取；仅已知摘要的清单可以从缓存返回。
        if let Some(digest) = &request_digest
            && let Some(bytes) = self
                .client
                .cached_metadata(
                    &url,
                    digest.as_str(),
                    expected_size,
                    self.client.limits().max_manifest_bytes(),
                )
                .await
        {
            return Ok(Some((from_utf8(&bytes)?.to_string(), digest.to_string())));
        }
        let (status, response_headers, bytes) = self
            .client
            .request_get_with_auth_retry(
                &url,
                Read::GetManifest,
                self.client.limits().max_manifest_bytes(),
            )
            .await?;

        if status == StatusCode::OK {
            let content_length =
                parse_content_length(&response_headers).map_err(OciError::Transport)?;
            let digest = verify_buffered_body(
                &url,
                request_digest.as_ref().map(ContentDigest::as_str),
                response_headers.get("Docker-Content-Digest"),
                expected_size,
                content_length,
                &bytes,
            )?;
            let body = from_utf8(&bytes)?;
            let cache_key =
                manifest_url(self.client.endpoint(), self.client.repo(), digest.as_str());
            self.client
                .cache_metadata(&cache_key, digest.as_str(), bytes.clone())
                .await;
            Ok(Some((body.to_string(), digest.to_string())))
        } else if status == StatusCode::NOT_FOUND {
            Ok(None)
        } else {
            Err(OciError::ManifestFetchFailed(status))
        }
    }

    pub async fn get(&self, tag: &str) -> Result<Option<String>, OciError> {
        self.get_with_digest(tag)
            .await
            .map(|manifest| manifest.map(|(body, _)| body))
    }

    fn initial_marker() -> Result<String, OciError> {
        Self::marker(ManagedKind::Initialized)
    }

    fn marker(kind: ManagedKind) -> Result<String, OciError> {
        // 空配置和唯一的空层都引用 {}，只保留固定用途，不能带入仓库和创建时间。
        let manifest = artifact_manifest(
            kind,
            Media::Empty,
            ContentDigest::from_bytes(b"{}"),
            EMPTY_CONFIG_SIZE,
        );
        Ok(manifest.to_json_string()?)
    }

    /// 独立于索引的固定空标记。仅重建任务在写入互斥区内切换，失败或取消后暂停仍然有效。
    pub async fn set_paused(&self, paused: bool) -> Result<(), OciError> {
        let kind = if paused {
            ManagedKind::Paused
        } else {
            ManagedKind::Complete
        };
        let body = Self::marker(kind)?;
        self.client
            .indexes()
            .commit_prepared(SCHEDULING, &body)
            .await
    }

    /// 从未执行过重建的包没有调度标记。未知内容与读取错误均不能放行。
    pub async fn scheduling_enabled(&self) -> Result<bool, OciError> {
        let complete = Self::marker(ManagedKind::Complete)?;
        Ok(self
            .get(SCHEDULING)
            .await?
            .is_none_or(|raw| raw == complete))
    }

    pub fn initial_marker_digest(&self) -> Result<String, OciError> {
        Ok(ContentDigest::from_bytes(Self::initial_marker()?.as_bytes()).to_string())
    }

    pub async fn has_initial_marker(&self) -> Result<bool, OciError> {
        let Some(body) = self.get(INITIAL_MARKER).await? else {
            return Ok(false);
        };
        if body != Self::initial_marker()? {
            return Err(OciError::InvalidDescriptor {
                target: INITIAL_MARKER.into(),
                details: DescriptorError::Marker,
            });
        }
        Ok(true)
    }

    pub async fn write_initial_marker(&self) -> Result<(), OciError> {
        self.put(INITIAL_MARKER, &Self::initial_marker()?).await?;
        Ok(())
    }

    /// 无凭据单独拉取已知存在的标记。首次 401 只是 Bearer challenge，并非拒绝匿名拉取。
    pub async fn anonymous_pull_denied(&self, tag: &str) -> Result<bool, OciError> {
        let client = OciClient::with_transport(
            self.client.authority(),
            self.client.repo(),
            RegistryCredentials::anonymous(),
            false,
            self.client.transport().clone(),
            self.client.limits().clone(),
        )?;
        let url = manifest_url(client.endpoint(), client.repo(), tag);
        let limit = client.limits().max_manifest_bytes();
        let transport = client.transport();
        let (status, headers, _) = transport
            .get(&url, client.get_auth_headers().await?, limit)
            .await?;
        if status != StatusCode::UNAUTHORIZED {
            return Ok(status == StatusCode::FORBIDDEN);
        }
        let Some(challenge) = parse_www_authenticate(&headers)? else {
            return Ok(false);
        };
        if challenge.realm() != client.endpoint().api_url("/token")
            || challenge.scope() != Some(&client.token_manager.default_scope())
            || challenge.service() != Some(GHCR_HOST)
        {
            return Ok(false);
        }
        match client.get_token(&challenge).await {
            Err(OciError::Token(TokenError::ExchangeFailed {
                status: StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
                ..
            })) => return Ok(true),
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        let headers = client.get_auth_headers().await?;
        if !headers.contains_key("Authorization") {
            // 畸形或失效的令牌会导致再次收到首次质询，不能把它视为拒绝。
            return Ok(false);
        }
        let (status, _, _) = transport.get(&url, headers, limit).await?;
        Ok(matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ))
    }

    /// 回收确认必须实时检查。200 即使没有摘要头也表示清单仍存在，只有 404 表示缺失。
    pub async fn exists_remote(&self, digest: &str) -> Result<bool, OciError> {
        let url = manifest_url(self.client.endpoint(), self.client.repo(), digest);
        let (status, _) = self
            .client
            .request_head_with_auth_retry(&url, Read::HeadManifest)
            .await?;
        match status {
            StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => Err(OciError::ManifestFetchFailed(status)),
        }
    }

    pub async fn head(&self, tag: &str) -> Result<Option<String>, OciError> {
        let url = manifest_url(self.client.endpoint(), self.client.repo(), tag);
        let (status, response_headers) = self
            .client
            .request_head_with_auth_retry(&url, Read::HeadManifest)
            .await?;
        if status == StatusCode::OK {
            Ok(response_headers
                .get("Docker-Content-Digest")
                .or_else(|| response_headers.get("ETag"))
                .and_then(|value| value.to_str().ok())
                .map(|value| {
                    value
                        .trim_matches('"')
                        .trim_start_matches("W/\"")
                        .trim_end_matches('"')
                        .to_string()
                }))
        } else if status == StatusCode::NOT_FOUND {
            Ok(None)
        } else {
            Err(OciError::ManifestFetchFailed(status))
        }
    }

    pub async fn list_tags(&self) -> Result<TagList, OciError> {
        let mut all_tags = Vec::new();
        let mut last_tag: Option<String> = None;
        let mut pages_fetched = 0usize;
        const PAGE_SIZE: usize = 100;
        const MAX_TAG_PAGES: usize = 10_000;
        const MAX_TAGS: usize = 2_000_000;
        loop {
            if pages_fetched >= MAX_TAG_PAGES {
                return Err(OciError::PaginationFailed {
                    repository: self.client.repo().to_string(),
                    cursor: last_tag.clone(),
                    pages_fetched,
                    collected_tags: all_tags.len(),
                    details: PaginationError::Pages(MAX_TAG_PAGES),
                });
            }
            let base_url = tags_url(self.client.endpoint(), self.client.repo());
            let url = match last_tag.as_deref() {
                Some(cursor) => with_last_cursor(&base_url, cursor),
                None => format!("{base_url}?n={PAGE_SIZE}"),
            };
            let _permit = self.client.acquire_buffered_read().await;
            let (status, _, body) = self
                .client
                .request_get_with_auth_retry(
                    &url,
                    Read::ListTags,
                    self.client.limits().max_manifest_bytes(),
                )
                .await
                .map_err(|error| OciError::PaginationFailed {
                    repository: self.client.repo().to_string(),
                    cursor: last_tag.clone(),
                    pages_fetched,
                    collected_tags: all_tags.len(),
                    details: PaginationError::Request(Box::new(error)),
                })?;
            if !status.is_success() {
                return Err(OciError::PaginationFailed {
                    repository: self.client.repo().to_string(),
                    cursor: last_tag.clone(),
                    pages_fetched,
                    collected_tags: all_tags.len(),
                    details: PaginationError::Status(status),
                });
            }
            let response: OciTagsListResponse =
                from_slice(&body).map_err(|error| OciError::PaginationFailed {
                    repository: self.client.repo().to_string(),
                    cursor: last_tag.clone(),
                    pages_fetched,
                    collected_tags: all_tags.len(),
                    details: PaginationError::Json(error),
                })?;
            pages_fetched += 1;
            if response.tags.is_empty() {
                // 标签数恰好是整页时，下一页为空才表示枚举结束。
                break;
            }
            let count = response.tags.len();
            let new_last = response.tags.last().cloned();
            if all_tags.len().saturating_add(count) > MAX_TAGS {
                return Err(OciError::PaginationFailed {
                    repository: self.client.repo().to_string(),
                    cursor: last_tag.clone(),
                    pages_fetched,
                    collected_tags: all_tags.len(),
                    details: PaginationError::Tags(MAX_TAGS),
                });
            }
            let previous_count = all_tags.len();
            all_tags.extend(response.tags);
            all_tags.sort();
            all_tags.dedup();
            if last_tag.is_some() && all_tags.len() == previous_count {
                return Err(OciError::PaginationFailed {
                    repository: self.client.repo().to_string(),
                    cursor: last_tag.clone(),
                    pages_fetched,
                    collected_tags: all_tags.len(),
                    details: PaginationError::Repeated,
                });
            }
            if count < PAGE_SIZE {
                break;
            }
            if new_last == last_tag || new_last.is_none() {
                return Err(OciError::PaginationFailed {
                    repository: self.client.repo().to_string(),
                    cursor: last_tag.clone(),
                    pages_fetched,
                    collected_tags: all_tags.len(),
                    details: PaginationError::Cursor,
                });
            }
            last_tag = new_last;
        }
        Ok(TagList {
            tags: all_tags,
            pages_fetched,
        })
    }

    pub async fn fetch_artifact(
        &self,
        tag_or_digest: &str,
    ) -> Result<Option<FetchedOciArtifact>, OciError> {
        let Some((body, digest)) = self.get_with_digest(tag_or_digest).await? else {
            return Ok(None);
        };
        let manifest = from_str::<OciArtifactManifest>(&body)?;
        manifest.validate_for(self.client.limits(), tag_or_digest)?;
        Ok(Some(FetchedOciArtifact { manifest, digest }))
    }

    pub async fn put(&self, tag: &str, manifest: &str) -> Result<(), OciError> {
        self.push(tag, manifest, false).await.map(drop)
    }

    /// 补建时禁止连带上传配置层，条件未满足时由调用方重新读取现有清单。
    pub(super) async fn create(&self, tag: &str, manifest: &str) -> Result<bool, OciError> {
        self.push(tag, manifest, true).await
    }

    async fn push(&self, tag: &str, manifest: &str, create_only: bool) -> Result<bool, OciError> {
        let limit = self.client.limits().max_manifest_bytes();
        let actual = manifest.len() as u64;
        if actual > limit {
            return Err(OciError::SizeLimitExceeded {
                target: tag.to_string(),
                limit,
                actual,
            });
        }
        #[derive(Deserialize)]
        struct Config {
            digest: ContentDigest,
        }
        #[derive(Deserialize)]
        struct Document {
            config: Option<Config>,
        }
        let document: Document = from_str(manifest)?;
        if !create_only
            && document
                .config
                .is_some_and(|config| config.digest.as_str() == EMPTY_CONFIG_DIGEST)
        {
            self.client.blobs().ensure_empty_config().await?;
        }
        let url = manifest_url(self.client.endpoint(), self.client.repo(), tag);
        let mut headers = self.client.get_auth_headers().await?;
        if create_only {
            headers.insert("If-None-Match", HeaderValue::from_static("*"));
        }
        headers.insert(
            "Content-Type",
            HeaderValue::from_static(OCI_IMAGE_MANIFEST_MEDIA_TYPE),
        );
        let status = self
            .client
            .request_put_bytes_with_auth_retry(
                &url,
                headers,
                Bytes::copy_from_slice(manifest.as_bytes()),
                Write::PushManifest,
            )
            .await?;
        if matches!(
            status,
            StatusCode::OK | StatusCode::CREATED | StatusCode::ACCEPTED
        ) {
            self.remember_manifest(manifest).await;
            info!("已上传 OCI 清单");
            Ok(true)
        } else if create_only
            && matches!(
                status,
                StatusCode::PRECONDITION_FAILED | StatusCode::CONFLICT
            )
        {
            Ok(false)
        } else {
            Err(OciError::ManifestPushFailed(status))
        }
    }

    async fn remember_manifest(&self, manifest: &str) {
        if self.client.transport().metadata_cache_stats().is_none() {
            return;
        }
        let bytes = Bytes::copy_from_slice(manifest.as_bytes());
        let digest = ContentDigest::from_bytes(&bytes);
        let key = manifest_url(self.client.endpoint(), self.client.repo(), digest.as_str());
        self.client
            .cache_metadata(&key, digest.as_str(), bytes)
            .await;
    }
}
