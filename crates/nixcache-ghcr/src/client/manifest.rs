use std::{str::from_utf8, time::Duration};

use bytes::Bytes;
use error2::prelude::*;
use http::{HeaderValue, StatusCode};
use nixcache_core::{
    json::{from_slice, from_str, json_error},
    runtime_debug, widen,
};
use serde::{Deserialize, Deserializer};

use super::{
    OciClient, ReadOperation as Read, WriteOperation as Write,
    endpoint::{manifest_url, tags_url, with_last_cursor},
    retention::{ManagedKind, artifact_manifest},
};
use crate::{
    DescriptorMediaType as Media, ManifestReference, OciImageManifest, OciTag,
    auth::{RegistryCredentials, parse_www_authenticate},
    backend::GHCR_HOST,
    error::{OciError, TokenError, descriptor_error, oci_error, pagination_error},
    integrity::{ContentDigest, digest_header, head_digest, verify_buffered_body},
    manifest::{
        EMPTY_CONFIG_SIZE, INITIAL_MARKER, OCI_IMAGE_MANIFEST_MEDIA_TYPE, OciArtifactManifest,
    },
    transport::{OciTransport, parse_content_length},
};

// 发布、复验和修复必须读到远端原文。一般元数据读取才允许在远端核实后复用本地副本。
enum Source {
    Registry,
    Metadata,
}

pub const SCHEDULING: OciTag = OciTag::literal("nixcache-scheduling");

/// 原始正文只能用于读取和字节核对。保留原文，避免重新编码改变清单摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct RawManifest {
    body: String,
    digest: ContentDigest,
}

impl RawManifest {
    pub fn new(body: String) -> Self {
        let digest = ContentDigest::from_bytes(body.as_bytes());
        Self { body, digest }
    }

    pub fn body(&self) -> &str {
        &self.body
    }

    pub fn digest(&self) -> &ContentDigest {
        &self.digest
    }

    pub fn into_body(self) -> String {
        self.body
    }

    pub fn into_digest(self) -> ContentDigest {
        self.digest
    }
}

#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedOciArtifact {
    manifest: OciArtifactManifest,
    raw: RawManifest,
}

impl FetchedOciArtifact {
    pub fn manifest(&self) -> &OciArtifactManifest {
        &self.manifest
    }

    pub fn digest(&self) -> &ContentDigest {
        self.raw.digest()
    }

    pub fn raw(&self) -> &RawManifest {
        &self.raw
    }

    pub(super) fn into_parts(self) -> (OciArtifactManifest, ContentDigest) {
        (self.manifest, self.raw.digest)
    }
}

/// 只允许清单构造模块创建待上传的字节。读取响应不能直接转交 PUT。
#[derive(Debug, Clone)]
#[must_use]
pub(super) struct ManifestUpload {
    image: OciImageManifest,
    raw: RawManifest,
}

impl ManifestUpload {
    pub(super) fn encode(image: OciImageManifest) -> Result<Self, OciError> {
        let body = image
            .to_json_string()
            .context(json_error::Encode2)
            .context(oci_error::Json2)?;
        Ok(Self {
            image,
            raw: RawManifest::new(body),
        })
    }

    pub(super) fn canonical(image: OciImageManifest) -> Result<Self, OciError> {
        let body = image
            .canonical_json()
            .context(json_error::Encode2)
            .context(oci_error::Json2)?;
        Ok(Self {
            image,
            raw: RawManifest::new(body),
        })
    }

    pub(super) fn parse(body: String) -> Result<Self, OciError> {
        let image = from_str(&body).context(oci_error::Json2)?;
        Ok(Self {
            image,
            raw: RawManifest::new(body),
        })
    }

    pub(super) fn image(&self) -> &OciImageManifest {
        &self.image
    }

    pub(super) fn raw(&self) -> &RawManifest {
        &self.raw
    }
}

#[derive(Deserialize)]
struct OciTagsListResponse {
    #[serde(deserialize_with = "deserialize_nullable_tags")]
    tags: Vec<OciTag>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct TagList {
    tags: Vec<OciTag>,
    pages_fetched: usize,
}

impl TagList {
    pub fn tags(&self) -> &[OciTag] {
        &self.tags
    }

    pub fn pages_fetched(&self) -> usize {
        self.pages_fetched
    }
}

fn deserialize_nullable_tags<'de, D>(deserializer: D) -> Result<Vec<OciTag>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<Vec<OciTag>>::deserialize(deserializer)?.unwrap_or_default())
}

/// Manifest 和 Tag 领域客户端。
pub struct ManifestClient<'a, T: OciTransport> {
    client: &'a OciClient<T>,
}

impl<'a, T: OciTransport + Clone> ManifestClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    /// ~~~compile_fail
    /// use nixcache_ghcr::{ManifestClient, MockRouterTransport};
    /// async fn raw(client: ManifestClient<'_, MockRouterTransport>) {
    ///     client.get_with_digest("../blobs/unchecked").await.unwrap();
    /// }
    /// ~~~
    pub async fn get_with_digest<'r>(
        &self,
        reference: impl Into<ManifestReference<'r>>,
    ) -> Result<Option<RawManifest>, OciError> {
        self.get_with_expected_size(reference.into(), None, Source::Registry)
            .await
            .attach()
    }

    /// 按 OCI 索引的子清单摘要和长度读取。
    pub async fn get_with_digest_and_size(
        &self,
        digest: &ContentDigest,
        expected_size: u64,
    ) -> Result<Option<RawManifest>, OciError> {
        self.get_with_expected_size(digest.into(), Some(expected_size), Source::Metadata)
            .await
            .attach()
    }

    async fn get_with_expected_size(
        &self,
        tag: ManifestReference<'_>,
        expected_size: Option<u64>,
        source: Source,
    ) -> Result<Option<RawManifest>, OciError> {
        if let Some(expected_size) = expected_size
            && expected_size > self.client.limits().max_manifest_bytes()
        {
            return oci_error::SizeLimitExceeded2 {
                target: tag.to_string(),
                limit: self.client.limits().max_manifest_bytes(),
                actual: expected_size,
            }
            .fail();
        }
        let _permit = self.client.acquire_buffered_read().await;
        let url = manifest_url(self.client.endpoint(), self.client.repo(), tag);
        let request_digest = tag.digest();
        // 可变 tag 必须实时读取；仅已知摘要的清单可以从缓存返回。
        if matches!(source, Source::Metadata)
            && let Some(digest) = request_digest
            && let Some(bytes) = self
                .client
                .cached_metadata(
                    &url,
                    digest,
                    expected_size,
                    self.client.limits().max_manifest_bytes(),
                )
                .await
        {
            let (status, headers) = self
                .client
                .request_head_with_auth_retry(&url, Read::HeadManifest)
                .await
                .attach()?;
            match status {
                StatusCode::NOT_FOUND => return Ok(None),
                StatusCode::OK => {}
                _ => return oci_error::ManifestFetchFailed2 { status }.fail(),
            }
            // 远端不提供长度时重新 GET。只证明存在不足以批准本地副本。
            if let Some(length) = parse_content_length(&headers).context(oci_error::Transport2)? {
                let digest = verify_buffered_body(
                    &url,
                    Some(digest),
                    digest_header(&url, &headers).attach()?,
                    expected_size,
                    Some(length),
                    &bytes,
                )
                .attach()?;
                return Ok(Some(RawManifest {
                    body: from_utf8(&bytes)
                        .context(oci_error::InvalidUtf8Manifest2)?
                        .to_string(),
                    digest,
                }));
            }
        }
        let (status, response_headers, bytes) = self
            .client
            .request_get_with_auth_retry(
                &url,
                Read::GetManifest,
                self.client.limits().max_manifest_bytes(),
            )
            .await
            .attach()?;

        if status == StatusCode::OK {
            let content_length =
                parse_content_length(&response_headers).context(oci_error::Transport2)?;
            let digest = verify_buffered_body(
                &url,
                request_digest,
                digest_header(&url, &response_headers).attach()?,
                expected_size,
                content_length,
                &bytes,
            )
            .attach()?;
            let body = from_utf8(&bytes).context(oci_error::InvalidUtf8Manifest2)?;
            let cache_key =
                manifest_url(self.client.endpoint(), self.client.repo(), (&digest).into());
            self.client
                .cache_metadata(&cache_key, &digest, bytes.clone())
                .await;
            Ok(Some(RawManifest {
                body: body.to_string(),
                digest,
            }))
        } else if status == StatusCode::NOT_FOUND {
            Ok(None)
        } else {
            oci_error::ManifestFetchFailed2 { status }.fail()
        }
    }

    fn initial_marker() -> Result<ManifestUpload, OciError> {
        Self::marker(ManagedKind::Initialized).attach()
    }

    fn marker(kind: ManagedKind) -> Result<ManifestUpload, OciError> {
        // 空配置和唯一的空层都引用 {}，只保留固定用途，不能带入仓库和创建时间。
        let manifest = artifact_manifest(
            kind,
            Media::Empty,
            ContentDigest::from_bytes(b"{}"),
            EMPTY_CONFIG_SIZE,
        );
        ManifestUpload::encode(manifest).attach()
    }

    /// 独立于索引的固定空标记。仅重建任务在写入互斥区内切换，失败或取消后暂停仍然有效。
    pub(crate) async fn set_paused(&self, paused: bool) -> Result<(), OciError> {
        let kind = if paused {
            ManagedKind::Paused
        } else {
            ManagedKind::Complete
        };
        let body = Self::marker(kind).attach()?;
        self.put(&SCHEDULING, &body).await.attach()?;
        self.confirm_commit(&SCHEDULING, body.raw().digest())
            .await
            .attach()
    }

    /// 从未执行过重建的包没有调度标记。未知内容与读取错误均不能放行。
    pub async fn scheduling_enabled(&self) -> Result<bool, OciError> {
        let complete = Self::marker(ManagedKind::Complete).attach()?;
        Ok(self
            .get_with_digest(&SCHEDULING)
            .await
            .attach()?
            .is_none_or(|raw| raw == complete.raw))
    }

    pub fn initial_marker_digest(&self) -> Result<ContentDigest, OciError> {
        Ok(Self::initial_marker().attach()?.raw.digest)
    }

    pub async fn has_initial_marker(&self) -> Result<bool, OciError> {
        let Some(body) = self.get_with_digest(&INITIAL_MARKER).await.attach()? else {
            return Ok(false);
        };
        if body != Self::initial_marker().attach()?.raw {
            return Err(descriptor_error::Marker2
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        Ok(true)
    }

    pub(crate) async fn write_initial_marker(&self) -> Result<(), OciError> {
        self.put(&INITIAL_MARKER, &Self::initial_marker().attach()?)
            .await
            .attach()?;
        Ok(())
    }

    /// 无凭据单独拉取已知存在的标记。首次 401 只是 Bearer challenge，并非拒绝匿名拉取。
    pub async fn anonymous_pull_denied(&self, tag: &OciTag) -> Result<bool, OciError> {
        let client = OciClient::with_transport(
            self.client.authority(),
            self.client.repo(),
            RegistryCredentials::anonymous(),
            false,
            self.client.transport().clone(),
            self.client.limits().clone(),
        )
        .attach()?;
        let url = manifest_url(client.endpoint(), client.repo(), tag.into());
        let limit = client.limits().max_manifest_bytes();
        let transport = client.transport();
        let (status, headers, _) = transport
            .get(&url, client.get_auth_headers().await, limit)
            .await
            .context(oci_error::Transport2)
            .map_err(OciError::classify_limit)?;
        if status != StatusCode::UNAUTHORIZED {
            return Ok(status == StatusCode::FORBIDDEN);
        }
        let Some(challenge) = parse_www_authenticate(&headers).attach()? else {
            return Ok(false);
        };
        if challenge.realm().to_string() != client.endpoint().api_url("/token")
            || challenge.scope() != Some(&client.token_manager.default_scope())
            || challenge.service() != Some(GHCR_HOST)
        {
            return Ok(false);
        }
        let token = match client.get_token(&challenge).await.attach() {
            Err(OciError::Token {
                source:
                    TokenError::ExchangeFailed {
                        status: StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
                        ..
                    },
                ..
            }) => return Ok(true),
            Err(error) => return Err(error),
            Ok(token) => token,
        };
        let headers = client.get_auth_headers().await;
        if headers.get("Authorization") != Some(token.authorization()) {
            // 畸形或失效的令牌会导致再次收到首次质询，不能把它视为拒绝。
            return Ok(false);
        }
        let (status, _, _) = transport
            .get(&url, headers, limit)
            .await
            .context(oci_error::Transport2)
            .map_err(OciError::classify_limit)?;
        Ok(matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ))
    }

    /// 回收确认必须实时检查。200 即使没有摘要头也表示清单仍存在，只有 404 表示缺失。
    pub async fn exists_remote(&self, digest: &ContentDigest) -> Result<bool, OciError> {
        let url = manifest_url(self.client.endpoint(), self.client.repo(), digest.into());
        let (status, _) = self
            .client
            .request_head_with_auth_retry(&url, Read::HeadManifest)
            .await
            .attach()?;
        match status {
            StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => oci_error::ManifestFetchFailed2 { status }.fail(),
        }
    }

    pub async fn head(&self, tag: &OciTag) -> Result<Option<ContentDigest>, OciError> {
        let url = manifest_url(self.client.endpoint(), self.client.repo(), tag.into());
        let (status, headers) = self
            .client
            .request_head_with_auth_retry(&url, Read::HeadManifest)
            .await
            .attach()?;
        match status {
            StatusCode::OK => head_digest(&url, &headers)
                .attach()?
                .map(Some)
                .ok_or_else(|| {
                    descriptor_error::MissingDigest2 { tag: tag.clone() }
                        .build()
                        .context(oci_error::InvalidDescriptor2)
                }),
            StatusCode::NOT_FOUND => Ok(None),
            _ => oci_error::ManifestFetchFailed2 { status }.fail(),
        }
    }

    pub async fn list_tags(&self) -> Result<TagList, OciError> {
        let mut all_tags = Vec::new();
        let mut last_tag: Option<OciTag> = None;
        let mut pages_fetched = 0usize;
        const PAGE_SIZE: usize = 100;
        const MAX_TAG_PAGES: usize = 10_000;
        const MAX_TAGS: usize = 2_000_000;
        loop {
            if pages_fetched >= MAX_TAG_PAGES {
                return Err(pagination_error::Pages2 {
                    value: MAX_TAG_PAGES,
                }
                .build()
                .context(oci_error::PaginationFailed2 {
                    repository: self.client.repo().clone(),
                    cursor: last_tag.clone(),
                    pages_fetched,
                    collected_tags: all_tags.len(),
                }));
            }
            let base_url = tags_url(self.client.endpoint(), self.client.repo());
            let url = match last_tag.as_ref() {
                Some(cursor) => with_last_cursor(&base_url, cursor.as_str()),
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
                .map_err(|error| {
                    error.context(pagination_error::Request2).context(
                        oci_error::PaginationFailed2 {
                            repository: self.client.repo().clone(),
                            cursor: last_tag.clone(),
                            pages_fetched,
                            collected_tags: all_tags.len(),
                        },
                    )
                })?;
            if !status.is_success() {
                return Err(pagination_error::Status2 { status }.build().context(
                    oci_error::PaginationFailed2 {
                        repository: self.client.repo().clone(),
                        cursor: last_tag.clone(),
                        pages_fetched,
                        collected_tags: all_tags.len(),
                    },
                ));
            }
            let response: OciTagsListResponse = from_slice(&body).map_err(|error| {
                error
                    .context(pagination_error::Json2)
                    .context(oci_error::PaginationFailed2 {
                        repository: self.client.repo().clone(),
                        cursor: last_tag.clone(),
                        pages_fetched,
                        collected_tags: all_tags.len(),
                    })
            })?;
            pages_fetched = pages_fetched.saturating_add(1);
            if response.tags.is_empty() {
                // 标签数恰好是整页时，下一页为空才表示枚举结束。
                break;
            }
            let count = response.tags.len();
            let new_last = response.tags.last().cloned();
            if all_tags.len().saturating_add(count) > MAX_TAGS {
                return Err(pagination_error::Tags2 { value: MAX_TAGS }.build().context(
                    oci_error::PaginationFailed2 {
                        repository: self.client.repo().clone(),
                        cursor: last_tag.clone(),
                        pages_fetched,
                        collected_tags: all_tags.len(),
                    },
                ));
            }
            let previous_count = all_tags.len();
            all_tags.extend(response.tags);
            all_tags.sort();
            all_tags.dedup();
            if last_tag.is_some() && all_tags.len() == previous_count {
                return Err(pagination_error::Repeated2.build().context(
                    oci_error::PaginationFailed2 {
                        repository: self.client.repo().clone(),
                        cursor: last_tag.clone(),
                        pages_fetched,
                        collected_tags: all_tags.len(),
                    },
                ));
            }
            if count < PAGE_SIZE {
                break;
            }
            if new_last == last_tag || new_last.is_none() {
                return Err(pagination_error::Cursor2.build().context(
                    oci_error::PaginationFailed2 {
                        repository: self.client.repo().clone(),
                        cursor: last_tag.clone(),
                        pages_fetched,
                        collected_tags: all_tags.len(),
                    },
                ));
            }
            last_tag = new_last;
        }
        Ok(TagList {
            tags: all_tags,
            pages_fetched,
        })
    }

    pub async fn fetch_artifact<'r>(
        &self,
        reference: impl Into<ManifestReference<'r>>,
    ) -> Result<Option<FetchedOciArtifact>, OciError> {
        let reference = reference.into();
        let Some(raw) = self
            .get_with_expected_size(reference, None, Source::Metadata)
            .await
            .attach()?
        else {
            return Ok(None);
        };
        let manifest = from_str::<OciArtifactManifest>(raw.body()).context(oci_error::Json2)?;
        manifest
            .validate_for(self.client.limits(), reference.as_str())
            .attach()?;
        Ok(Some(FetchedOciArtifact { manifest, raw }))
    }

    /// 仅提交后读回可变标签，不重放写入。GHCR 可能短暂返回上一版。
    pub(super) async fn confirm_commit(
        &self,
        tag: &OciTag,
        expected: &ContentDigest,
    ) -> Result<(), OciError> {
        let mut actual = None;
        // 沿用首次建包的可见性等待时间，立即读取后按秒指数退避。
        for delay in [0, 1, 2, 4] {
            if delay != 0 {
                self.client
                    .transport()
                    .sleep(Duration::from_secs(delay))
                    .await;
            }
            actual = self
                .get_with_digest(tag)
                .await
                .attach()?
                .map(RawManifest::into_digest);
            if actual.as_ref() == Some(expected) {
                return Ok(());
            }
        }
        oci_error::IndexNotVisible2 {
            tag: tag.clone(),
            expected: expected.clone(),
            actual,
        }
        .fail()
    }

    pub(super) async fn put(
        &self,
        tag: &OciTag,
        manifest: &ManifestUpload,
    ) -> Result<(), OciError> {
        match self.push(tag, manifest, false).await.attach()? {
            true => Ok(()),
            false => unreachable!("无条件写入不能返回创建冲突"),
        }
    }

    /// 补建时禁止连带上传配置层，条件未满足时由调用方重新读取现有清单。
    pub(super) async fn create(
        &self,
        tag: &OciTag,
        manifest: &ManifestUpload,
    ) -> Result<bool, OciError> {
        self.push(tag, manifest, true).await.attach()
    }

    async fn push(
        &self,
        tag: &OciTag,
        upload: &ManifestUpload,
        create_only: bool,
    ) -> Result<bool, OciError> {
        upload
            .image
            .validate_for(self.client.limits(), tag.as_str())
            .attach()?;
        let manifest = upload.raw.body();
        let limit = self.client.limits().max_manifest_bytes();
        let actual = widen(manifest.len());
        if actual > limit {
            return oci_error::SizeLimitExceeded2 {
                target: tag.to_string(),
                limit,
                actual,
            }
            .fail();
        }
        if !create_only {
            self.client.blobs().ensure_empty_config().await.attach()?;
        }
        let url = manifest_url(self.client.endpoint(), self.client.repo(), tag.into());
        let mut headers = self.client.get_auth_headers().await;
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
            .await
            .attach()?;
        if matches!(
            status,
            StatusCode::OK | StatusCode::CREATED | StatusCode::ACCEPTED
        ) {
            self.remember_manifest(&upload.raw).await;
            runtime_debug!("已上传 OCI 清单");
            Ok(true)
        } else if create_only
            && matches!(
                status,
                StatusCode::PRECONDITION_FAILED | StatusCode::CONFLICT
            )
        {
            Ok(false)
        } else {
            oci_error::ManifestPushFailed2 { status }.fail()
        }
    }

    async fn remember_manifest(&self, raw: &RawManifest) {
        if self.client.transport().metadata_cache_stats().is_none() {
            return;
        }
        let bytes = Bytes::copy_from_slice(raw.body().as_bytes());
        let key = manifest_url(
            self.client.endpoint(),
            self.client.repo(),
            raw.digest().into(),
        );
        self.client.cache_metadata(&key, raw.digest(), bytes).await;
    }
}
