use crate::error::oci_error;
use crate::error::upload_location_error;
use bytes::{Bytes, BytesMut};
use error2::prelude::*;
use futures_util::StreamExt;
use http::{HeaderValue, StatusCode, header::LOCATION};
use nixcache_core::widen;
use serde::Serialize;
use tracing::{info, warn};

use super::{
    WriteOperation as Write,
    blob::BlobClient,
    endpoint::{blob_url, resolved_location, upload_url, with_digest},
};
use crate::{
    BlobTransfer, ReqwestTransport, ZstdCodec,
    codec::{DEFAULT_ZSTD_COMPRESSION_LEVEL, encode_metadata},
    error::OciError,
    integrity::ContentDigest,
    manifest::EMPTY_CONFIG_DIGEST,
    transport::{HashingStream, OciTransport},
};

impl BlobClient<'_, ReqwestTransport> {
    /// 只观察此 NAR 的发送。命中 HEAD、写入配置或清单均不算此路径上传。
    pub async fn push_tracked_stream(
        &self,
        stream: <ReqwestTransport as OciTransport>::BodyStream,
        transfer: BlobTransfer,
    ) -> Result<(ContentDigest, u64), OciError> {
        let mut client = self.client.clone();
        client.transport.transfer = Some(transfer);
        client.blobs().push_stream(stream).await.attach()
    }
}

impl<'a, T: OciTransport + Clone> BlobClient<'a, T> {
    async fn abort_upload_session(&self, session_url: &str) {
        match self
            .client
            .request_delete_with_auth_retry(session_url, Write::AbortUpload)
            .await
            .attach()
        {
            Ok(status) if status.is_success() || status == StatusCode::NOT_FOUND => {}
            Ok(status) => warn!(
                "Best-effort upload session abort returned unexpected status {}",
                status
            ),
            Err(error) => {
                warn!(target:"nixcache::diagnostic", "无法中止上传会话\n{}",error.backtrace().error_message())
            }
        }
    }

    async fn execute_two_step_put(
        &self,
        digest: &ContentDigest,
        bytes: Bytes,
    ) -> Result<(), OciError> {
        let upload_init_url = upload_url(self.client.endpoint(), self.client.repo());
        let (status, response_headers) = self
            .client
            .request_post_with_auth_retry(&upload_init_url, Write::InitializeUpload)
            .await
            .attach()?;
        if !status.is_success() {
            return oci_error::BlobUploadFailed2 { status }.fail();
        }

        let mut locations = response_headers.get_all(LOCATION).iter();
        let location = locations
            .next()
            .context(upload_location_error::Missing2)
            .context(oci_error::UploadLocation2)?;
        if locations.next().is_some() {
            return Err(upload_location_error::Duplicate2
                .build()
                .context(oci_error::UploadLocation2));
        }
        let location = location
            .to_str()
            .context(upload_location_error::Unreadable2)
            .context(oci_error::UploadLocation2)?;
        let session_url = resolved_location(self.client.endpoint(), location).attach()?;
        let put_url = with_digest(&session_url, digest);
        let mut headers = self.client.get_auth_headers().await;
        headers.insert(
            "Content-Type",
            HeaderValue::from_static("application/octet-stream"),
        );

        let result = async {
            let put_status = self
                .client
                .request_put_bytes_with_auth_retry(&put_url, headers, bytes, Write::UploadBlob)
                .await
                .attach()?;
            if matches!(
                put_status,
                StatusCode::CREATED | StatusCode::ACCEPTED | StatusCode::OK
            ) {
                info!("已上传内容");
                Ok(())
            } else {
                oci_error::BlobUploadFailed2 { status: put_status }.fail()
            }
        }
        .await
        .attach();

        if result.is_err() {
            self.abort_upload_session(&session_url).await;
        }
        result
    }

    pub async fn push_bytes(&self, bytes: Bytes) -> Result<ContentDigest, OciError> {
        let digest = ContentDigest::from_bytes(&bytes);
        self.upload_if_missing(digest, bytes).await.attach()
    }

    async fn upload_if_missing(
        &self,
        digest: ContentDigest,
        bytes: Bytes,
    ) -> Result<ContentDigest, OciError> {
        if self.head(&digest).await.attach()? {
            info!("内容已存在，跳过上传");
        } else {
            self.execute_two_step_put(&digest, bytes).await.attach()?;
        }
        Ok(digest)
    }

    pub async fn ensure_empty_config(&self) -> Result<(), OciError> {
        let digest = self.push_bytes(Bytes::from_static(b"{}")).await.attach()?;
        if digest.as_str() != EMPTY_CONFIG_DIGEST {
            return oci_error::DigestMismatch2 {
                target: "empty config".to_string(),
                expected: ContentDigest::parse(EMPTY_CONFIG_DIGEST).attach()?,
                actual: digest,
            }
            .fail();
        }
        Ok(())
    }

    /// GHCR 上传前必须知道完整摘要。流读取失败时不会创建上传会话。
    pub async fn push_stream(
        &self,
        stream: T::BodyStream,
    ) -> Result<(ContentDigest, u64), OciError> {
        let (mut stream, state) = HashingStream::new(stream);
        let mut buffer = BytesMut::new();
        while let Some(item) = stream.next().await {
            buffer.extend_from_slice(&item.context(oci_error::Transport2)?);
        }
        let digest = state
            .digest()
            .context(oci_error::UploadDigestUnavailable2)?;
        let digest = self
            .upload_if_missing(digest, buffer.freeze())
            .await
            .attach()?;
        Ok((digest, state.bytes_streamed()))
    }

    pub async fn push_zstd<S: Serialize>(
        &self,
        data: &S,
    ) -> Result<(ContentDigest, u64, u64), OciError> {
        self.push_zstd_inner(data, false).await.attach()
    }

    /// 元数据发布成功后同时预热本地副本，供下一个进程按内容摘要复用。
    pub async fn push_zstd_metadata<S: Serialize>(
        &self,
        data: &S,
    ) -> Result<(ContentDigest, u64, u64), OciError> {
        self.push_zstd_inner(data, true).await.attach()
    }

    async fn push_zstd_inner<S: Serialize>(
        &self,
        data: &S,
        metadata: bool,
    ) -> Result<(ContentDigest, u64, u64), OciError> {
        let encoded = encode_metadata(data).attach()?;
        let uncompressed_size = widen(encoded.len());
        let limits = self.client.limits();
        if metadata && uncompressed_size > limits.max_index_uncompressed_bytes() {
            return oci_error::SizeLimitExceeded2 {
                target: "uncompressed index metadata",
                limit: limits.max_index_uncompressed_bytes(),
                actual: uncompressed_size,
            }
            .fail();
        }
        let compressed_bytes = ZstdCodec::compress(&encoded, DEFAULT_ZSTD_COMPRESSION_LEVEL)
            .context(oci_error::Compression2)?;
        let compressed_size = widen(compressed_bytes.len());
        if metadata && compressed_size > limits.max_buffered_blob_bytes() {
            return oci_error::SizeLimitExceeded2 {
                target: "compressed index metadata",
                limit: limits.max_buffered_blob_bytes(),
                actual: compressed_size,
            }
            .fail();
        }
        let pushed_digest = self.push_bytes(compressed_bytes.clone()).await.attach()?;
        if metadata {
            let url = blob_url(self.client.endpoint(), self.client.repo(), &pushed_digest);
            self.client
                .cache_metadata(&url, &pushed_digest, compressed_bytes)
                .await;
        }
        Ok((pushed_digest, compressed_size, uncompressed_size))
    }
}
