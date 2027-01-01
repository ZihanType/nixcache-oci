use crate::error::descriptor_error;
use crate::error::oci_error;
use bytes::Bytes;
use error2::prelude::*;
use http::{HeaderMap, StatusCode};
use nixcache_core::widen;

use super::{OciClient, ReadOperation as Read, endpoint};
use crate::{
    error::OciError,
    integrity::{ContentDigest, digest_header, verify_buffered_body, verify_digest},
    manifest::{DescriptorMediaType as Media, OciDescriptor},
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

    /// ~~~compile_fail
    /// use nixcache_ghcr::{BlobClient, MockRouterTransport};
    /// async fn raw(client: BlobClient<'_, MockRouterTransport>) {
    ///     client.head_size("sha256:unparsed").await.unwrap();
    /// }
    /// ~~~
    pub async fn head_size(&self, digest: &ContentDigest) -> Result<Option<u64>, OciError> {
        let url = self.url(digest);
        let (status, headers) = self
            .client
            .request_head_with_auth_retry(&url, Read::HeadBlob)
            .await
            .attach()?;
        match status {
            StatusCode::OK => {
                verify_digest(&url, None, digest_header(&url, &headers).attach()?, digest)
                    .attach()?;
                parse_content_length(&headers)
                    .context(oci_error::Transport2)?
                    .map(Some)
                    .ok_or_else(|| {
                        descriptor_error::MissingLength2 {
                            digest: digest.clone(),
                        }
                        .build()
                        .context(oci_error::InvalidDescriptor2)
                    })
            }
            StatusCode::NOT_FOUND => Ok(None),
            _ => oci_error::BlobCheckFailed2 { status }.fail(),
        }
    }

    pub async fn head(&self, digest: &ContentDigest) -> Result<bool, OciError> {
        let url = self.url(digest);
        let (status, headers) = self
            .client
            .request_head_with_auth_retry(&url, Read::HeadBlob)
            .await
            .attach()?;

        if status == StatusCode::OK {
            verify_digest(&url, None, digest_header(&url, &headers).attach()?, digest).attach()?;
            Ok(true)
        } else if status == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            oci_error::BlobCheckFailed2 { status }.fail()
        }
    }

    pub async fn get(&self, digest: &ContentDigest) -> Result<Bytes, OciError> {
        self.get_verified(digest, None, false).await.attach()
    }

    /// 按完整 OCI descriptor 读取 blob；descriptor 的 size 是完整性上下文的一部分。
    pub async fn get_descriptor(&self, descriptor: &OciDescriptor) -> Result<Bytes, OciError> {
        descriptor
            .validate_for(
                "blob descriptor",
                self.client.limits().max_buffered_blob_bytes(),
            )
            .attach()?;
        self.get_verified(&descriptor.digest, Some(descriptor.size), false)
            .await
            .attach()
    }

    /// 只有根索引、分片和账本可复用缓存；NAR 读取保持原有校验和网络行为。
    pub async fn get_metadata_descriptor(
        &self,
        descriptor: &OciDescriptor,
    ) -> Result<Bytes, OciError> {
        if !matches!(descriptor.media_type, Media::Cache(_) | Media::Ledger) {
            return self.get_descriptor(descriptor).await.attach();
        }
        descriptor
            .validate_for(
                "metadata descriptor",
                self.client.limits().max_buffered_blob_bytes(),
            )
            .attach()?;
        self.get_verified(&descriptor.digest, Some(descriptor.size), true)
            .await
            .attach()
    }

    pub async fn get_with_descriptor(&self, descriptor: &OciDescriptor) -> Result<Bytes, OciError> {
        self.get_descriptor(descriptor).await.attach()
    }

    async fn get_verified(
        &self,
        digest: &ContentDigest,
        expected_size: Option<u64>,
        metadata: bool,
    ) -> Result<Bytes, OciError> {
        let _permit = self.client.acquire_buffered_read().await;
        let url = self.url(digest);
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
            let actual =
                self.head_size(digest)
                    .await
                    .attach()?
                    .context(oci_error::BlobNotFound2 {
                        digest: digest.clone(),
                    })?;
            let expected = widen(bytes.len());
            if actual != expected {
                return oci_error::SizeMismatch2 {
                    target: digest.to_string(),
                    expected,
                    actual,
                }
                .fail();
            }
            return Ok(bytes);
        }
        let (status, response_headers, bytes) = self
            .client
            .request_get_with_auth_retry(
                &url,
                Read::GetBlob,
                self.client.limits().max_buffered_blob_bytes(),
            )
            .await
            .attach()?;

        if status.is_success() {
            let content_length =
                parse_content_length(&response_headers).context(oci_error::Transport2)?;
            let actual = verify_buffered_body(
                &url,
                Some(digest),
                digest_header(&url, &response_headers).attach()?,
                expected_size,
                content_length,
                &bytes,
            )
            .attach()?;
            if metadata {
                self.client
                    .cache_metadata(&url, &actual, bytes.clone())
                    .await;
            }
            Ok(bytes)
        } else if status == StatusCode::NOT_FOUND {
            oci_error::BlobNotFound2 {
                digest: digest.clone(),
            }
            .fail()
        } else {
            oci_error::BlobDownloadFailed2 { status }.fail()
        }
    }

    pub async fn stream(
        &self,
        digest: &ContentDigest,
    ) -> Result<OciBlobStream<VerifiedBlobStream<T::BodyStream>>, OciError> {
        self.stream_range(digest, &HeaderMap::new()).await.attach()
    }

    pub fn url(&self, digest: &ContentDigest) -> String {
        endpoint::blob_url(self.client.endpoint(), self.client.repo(), digest)
    }

    pub async fn stream_range(
        &self,
        digest: &ContentDigest,
        request: &HeaderMap,
    ) -> Result<OciBlobStream<VerifiedBlobStream<T::BodyStream>>, OciError> {
        let url = self.url(digest);
        let (status, headers, stream) = self
            .client
            .request_stream_with_auth_retry(
                &url,
                Read::StreamBlob,
                self.client.limits().max_streamed_blob_bytes(),
                range_headers(request),
            )
            .await
            .attach()?;

        if matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
            let limit = self.client.limits().max_streamed_blob_bytes();
            let verified = if status == StatusCode::PARTIAL_CONTENT {
                let range = validate_partial(request, &headers).attach()?;
                VerifiedBlobStream::partial(stream, url, range, limit).attach()?
            } else {
                VerifiedBlobStream::new(stream, url, digest, &headers, limit).attach()?
            };
            let length = verified.content_length();
            Ok(OciBlobStream::new(status, headers, verified, length))
        } else if status == StatusCode::NOT_FOUND {
            oci_error::BlobNotFound2 {
                digest: digest.clone(),
            }
            .fail()
        } else {
            oci_error::BlobDownloadFailed2 { status }.fail()
        }
    }
}
