// 缓存内容只是可丢弃的副本；身份由实时入口给出的摘要及描述符决定。
use bytes::Bytes;

use super::OciClient;
use crate::{ContentDigest, transport::OciTransport};

impl<T: OciTransport + Clone> OciClient<T> {
    pub(super) async fn cached_metadata(
        &self,
        key: &str,
        digest: &ContentDigest,
        size: Option<u64>,
        limit: u64,
    ) -> Option<Bytes> {
        let bytes = self
            .transport()
            .cached_metadata(key, digest, size, limit)
            .await?;
        if bytes.len() as u64 > limit
            || size.is_some_and(|size| bytes.len() as u64 != size)
            || ContentDigest::from_bytes(&bytes) != *digest
        {
            return None;
        }
        Some(bytes)
    }

    pub(super) async fn cache_metadata(&self, key: &str, digest: &ContentDigest, bytes: Bytes) {
        if self.transport().metadata_cache_stats().is_some()
            && ContentDigest::from_bytes(&bytes) == *digest
        {
            self.transport().cache_metadata(key, digest, bytes).await;
        }
    }
}
