use bytes::Bytes;
use http::{HeaderMap, StatusCode};

use super::{OciClient, endpoint, retention::LEDGER_MEDIA_TYPE};
use crate::{
    error::OciError,
    integrity::{ContentDigest, verify_buffered_body},
    manifest::{CacheLayerMediaTypeV10, OciDescriptor},
    range::{range_headers, validate_partial},
    transport::{OciBlobStream, OciTransport, VerifiedBlobStream, parse_content_length},
};

/// Blob 读取和上传领域客户端。
pub struct BlobClient<'a, T: OciTransport> {
    pub(super) client: &'a OciClient<T>,
}

impl<'a, T: OciTransport + Clone> BlobClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    pub async fn head_size(&self, digest: &str) -> Result<Option<u64>, OciError> {
        let url = endpoint::blob_url(self.client.endpoint(), self.client.repo(), digest);
        let (status, headers) = self
            .client
            .request_head_with_auth_retry(&url, "head blob")
            .await?;
        match status {
            StatusCode::OK => parse_content_length(&headers)?.map(Some).ok_or_else(|| {
                OciError::InvalidDescriptor {
                    target: digest.to_owned(),
                    details: "HEAD response missing content length".into(),
                }
            }),
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(OciError::BlobCheckFailed(status)),
        }
    }

    pub async fn head(&self, digest: &str) -> Result<bool, OciError> {
        let url = endpoint::blob_url(self.client.endpoint(), self.client.repo(), digest);
        let (status, _) = self
            .client
            .request_head_with_auth_retry(&url, "head blob")
            .await?;

        if status == StatusCode::OK {
            Ok(true)
        } else if status == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(OciError::BlobCheckFailed(status))
        }
    }

    pub async fn get(&self, digest: &str) -> Result<Bytes, OciError> {
        self.get_verified(digest, None, false).await
    }

    /// 按完整 OCI descriptor 读取 blob；descriptor 的 size 是完整性上下文的一部分。
    pub async fn get_descriptor(&self, descriptor: &OciDescriptor) -> Result<Bytes, OciError> {
        descriptor.validate_for(
            "blob descriptor",
            self.client.limits().max_buffered_blob_bytes(),
        )?;
        self.get_verified(&descriptor.digest, Some(descriptor.size), false)
            .await
    }

    /// 只有根索引、分片和账本可复用缓存；NAR 读取保持原有校验和网络行为。
    pub async fn get_metadata_descriptor(
        &self,
        descriptor: &OciDescriptor,
    ) -> Result<Bytes, OciError> {
        if !matches!(
            descriptor.media_type.as_str(),
            CacheLayerMediaTypeV10::ROOT_INDEX_V10_ZSTD
                | CacheLayerMediaTypeV10::SHARD_DATA_V10_ZSTD
                | LEDGER_MEDIA_TYPE
        ) {
            return self.get_descriptor(descriptor).await;
        }
        descriptor.validate_for(
            "metadata descriptor",
            self.client.limits().max_buffered_blob_bytes(),
        )?;
        self.get_verified(&descriptor.digest, Some(descriptor.size), true)
            .await
    }

    pub async fn get_with_descriptor(&self, descriptor: &OciDescriptor) -> Result<Bytes, OciError> {
        self.get_descriptor(descriptor).await
    }

    async fn get_verified(
        &self,
        digest: &str,
        expected_size: Option<u64>,
        metadata: bool,
    ) -> Result<Bytes, OciError> {
        let _permit = self.client.acquire_buffered_read().await;
        ContentDigest::parse(digest)?;
        let url = endpoint::blob_url(self.client.endpoint(), self.client.repo(), digest);
        if metadata
            && let Some(bytes) = self
                .client
                .cached_metadata(
                    &url,
                    digest,
                    expected_size,
                    self.client.limits().max_buffered_blob_bytes(),
                )
                .await
        {
            return Ok(bytes);
        }
        let (status, response_headers, bytes) = self
            .client
            .request_get_with_auth_retry(
                &url,
                "get blob",
                self.client.limits().max_buffered_blob_bytes(),
            )
            .await?;

        if status.is_success() {
            let content_length =
                parse_content_length(&response_headers).map_err(OciError::Transport)?;
            verify_buffered_body(
                &url,
                Some(digest),
                response_headers.get("Docker-Content-Digest"),
                expected_size,
                content_length,
                &bytes,
            )?;
            if metadata {
                self.client
                    .cache_metadata(&url, digest, bytes.clone())
                    .await;
            }
            Ok(bytes)
        } else if status == StatusCode::NOT_FOUND {
            Err(OciError::BlobNotFound {
                digest: digest.to_string(),
            })
        } else {
            Err(OciError::BlobDownloadFailed(status))
        }
    }

    pub async fn stream(
        &self,
        digest: &str,
    ) -> Result<OciBlobStream<VerifiedBlobStream<T::BodyStream>>, OciError> {
        self.stream_range(digest, &HeaderMap::new()).await
    }

    pub fn url(&self, digest: &str) -> Result<String, OciError> {
        ContentDigest::parse(digest)?;
        Ok(endpoint::blob_url(
            self.client.endpoint(),
            self.client.repo(),
            digest,
        ))
    }

    pub async fn stream_range(
        &self,
        digest: &str,
        request: &HeaderMap,
    ) -> Result<OciBlobStream<VerifiedBlobStream<T::BodyStream>>, OciError> {
        ContentDigest::parse(digest)?;
        let url = endpoint::blob_url(self.client.endpoint(), self.client.repo(), digest);
        let (status, headers, stream) = self
            .client
            .request_stream_with_auth_retry(
                &url,
                "stream blob",
                self.client.limits().max_streamed_blob_bytes(),
                range_headers(request),
            )
            .await?;

        if matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
            let verified = VerifiedBlobStream::new(
                stream,
                &url,
                digest,
                &headers,
                self.client.limits().max_streamed_blob_bytes(),
            )?;
            let verified = if status == StatusCode::PARTIAL_CONTENT {
                validate_partial(request, &headers)?;
                verified.partial()
            } else {
                verified
            };
            Ok(OciBlobStream::new(status, headers, verified))
        } else if status == StatusCode::NOT_FOUND {
            Err(OciError::BlobNotFound {
                digest: digest.to_string(),
            })
        } else {
            Err(OciError::BlobDownloadFailed(status))
        }
    }
}
