// 缓存内容只是可丢弃的副本；身份由实时入口给出的摘要及描述符决定。
use bytes::Bytes;

use super::OciClient;
use crate::{integrity::verify_buffered_body, transport::OciTransport};

impl<T: OciTransport + Clone> OciClient<T> {
    pub(super) async fn cached_metadata(
        &self,
        key: &str,
        digest: &str,
        size: Option<u64>,
        limit: u64,
    ) -> Option<Bytes> {
        let bytes = self
            .transport()
            .cached_metadata(key, digest, size, limit)
            .await?;
        if bytes.len() as u64 > limit
            || verify_buffered_body(key, Some(digest), None, size, None, &bytes).is_err()
        {
            return None;
        }
        Some(bytes)
    }

    pub(super) async fn cache_metadata(&self, key: &str, digest: &str, bytes: Bytes) {
        if self.transport().metadata_cache_stats().is_some()
            && verify_buffered_body(key, Some(digest), None, None, None, &bytes).is_ok()
        {
            self.transport().cache_metadata(key, digest, bytes).await;
        }
    }
}
