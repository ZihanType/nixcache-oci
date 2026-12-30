//! 只从 GHCR 同步已提交的全局生产索引。归档始终按签名条目的完整文件名匹配。
use crate::server::error::proxy_index_error;
use error2::prelude::*;
use std::{sync::Arc, time::Duration};

use arc_swap::ArcSwap;
use nixcache_core::{IndexEntry, PublicKey, StoreHash, lookup::NarRequest};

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
        store_hash: &StoreHash,
    ) -> Result<Option<IndexEntry>, ProxyIndexError> {
        let result = self.live.lookup(store_hash, self.ttl).await.attach();
        if matches!(result, Err(ProxyIndexError::Isolated { .. })) {
            return result;
        }
        self.set_remote_status(
            result.is_ok(),
            result.as_ref().err().map(ToString::to_string),
        );
        result
    }

    pub(super) async fn find_nar(
        &self,
        request: &NarRequest<'_>,
    ) -> Result<Option<IndexEntry>, ProxyIndexError> {
        let Some(hash) = request.hash() else {
            // 官方归档名可能不含 Store 哈希，刷新失败时同样禁止回源。
            self.live.ensure_current(self.ttl).await.attach()?;
            return Ok(None);
        };
        Ok(self
            .lookup(hash)
            .await
            .attach()?
            .filter(|entry| request.matches(entry)))
    }

    // GHCR 的缺失不能单独证明隔离。跳过命中有效期，以最新已验签视图裁定。
    pub(super) async fn confirm_missing(&self, name: &str) -> Result<(), ProxyIndexError> {
        self.force_refresh().await.attach()?;
        let request = NarRequest::new(name);
        let hash = request.hash().context(proxy_index_error::Integrity2)?;
        if self.live.current(hash).attach()?.is_some() {
            return proxy_index_error::Unavailable2.fail();
        }
        Ok(())
    }

    pub(super) fn public_key(&self) -> &PublicKey {
        &self.live.key
    }

    pub(super) fn counts(&self) -> (usize, usize) {
        (self.live.baseline.len(), self.live.len())
    }

    pub(super) async fn force_refresh(&self) -> Result<usize, ProxyIndexError> {
        let result = self.live.refresh().await.attach();
        self.set_remote_status(
            result.is_ok(),
            result.as_ref().err().map(ToString::to_string),
        );
        result
    }
}
