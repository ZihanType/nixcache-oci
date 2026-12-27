//! 只从 Worker 同步生产索引。归档始终按签名条目的完整文件名匹配。
use std::{sync::Arc, time::Duration};

use arc_swap::ArcSwap;
use nixcache_core::{IndexEntry, NarDigest, StoreHash, lookup::NarRequest};

use super::{error::ProxyIndexError, live::LiveIndex};

#[derive(Clone)]
pub(super) struct CacheIndex {
    pub(super) live: Arc<LiveIndex>,
    upstream: Vec<String>,
    pub(super) ttl: Duration,
    status: Arc<ArcSwap<(bool, Option<String>)>>,
}

impl CacheIndex {
    pub(super) fn new(live: LiveIndex, upstream: Vec<String>, ttl: Duration) -> Self {
        Self {
            live: Arc::new(live),
            upstream,
            ttl,
            status: Arc::new(ArcSwap::from_pointee((true, None))),
        }
    }

    pub(super) fn upstream_caches(&self) -> &[String] {
        &self.upstream
    }

    pub(super) fn remote_status(&self) -> (bool, Option<String>) {
        self.status.load().as_ref().clone()
    }

    pub(super) fn set_remote_status(&self, connected: bool, error: Option<String>) {
        self.status.store(Arc::new((connected, error)));
    }

    pub(super) async fn lookup(
        &self,
        store_hash: &str,
    ) -> Result<Option<IndexEntry>, ProxyIndexError> {
        let hash = StoreHash::parse(store_hash).map_err(|_| ProxyIndexError::Integrity)?;
        let result = self.live.lookup(hash, self.ttl).await;
        self.set_remote_status(
            result.is_ok(),
            result.as_ref().err().map(ToString::to_string),
        );
        result
    }

    pub(super) async fn find_nar(
        &self,
        name: &str,
    ) -> Result<Option<(NarDigest, Option<u64>)>, ProxyIndexError> {
        let request = NarRequest::new(name);
        let Some(hash) = request.hash() else {
            return Ok(None);
        };
        Ok(self.lookup(hash.as_str()).await?.and_then(|entry| {
            let size = entry.narinfo_meta.file_size;
            request.resolve(entry).map(|digest| (digest, size))
        }))
    }

    pub(super) fn public_key(&self) -> &str {
        &self.live.key
    }

    pub(super) fn counts(&self) -> (usize, usize) {
        (self.live.baseline.len(), self.live.len())
    }

    pub(super) async fn force_refresh(&self) -> Result<usize, ProxyIndexError> {
        let result = self.live.refresh().await;
        self.set_remote_status(
            result.is_ok(),
            result.as_ref().err().map(ToString::to_string),
        );
        result
    }
}
