// 缓存内容只是可丢弃的副本；身份由实时入口给出的摘要及描述符决定。
use bytes::Bytes;
use nixcache_core::widen;

use super::OciClient;
use crate::{ContentDigest, transport::OciTransport};

impl<T: OciTransport + Clone> OciClient<T> {
    /// `None` 表示没有通过摘要和大小校验的本地副本，调用方必须读取远端。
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
        if widen(bytes.len()) > limit
            || size.is_some_and(|size| widen(bytes.len()) != size)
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
