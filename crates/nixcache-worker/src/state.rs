use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use arc_swap::{ArcSwap, ArcSwapOption};
use nixcache_core::{CacheIndexRoot, NarDigest, ShardDataPayload};
use scc::HashMap as SccHashMap;
use worker::js_sys::Date;

// 同一批递归查询在两秒内复用已成功确认的清单摘要，避免每个缺失项都向 GHCR 发 HEAD。
const REVALIDATE_DEBOUNCE_MS: u64 = 2_000;

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteHealthState {
    pub connected: bool,
    pub last_error: Option<String>,
    pub last_updated_ms: f64,
}

impl Default for RemoteHealthState {
    fn default() -> Self {
        Self {
            connected: true,
            last_error: None,
            last_updated_ms: 0.0,
        }
    }
}

#[derive(Debug)]
pub struct CachedBaselineEntry {
    pub root: CacheIndexRoot,
    pub manifest_digest: String,
    pub expires_at: f64,
    pub last_revalidate_ms: AtomicU64,
}

impl CachedBaselineEntry {
    /// 只有实际完成核对才进入复用窗口，失败和正在执行的请求都不能证明缺失。
    pub fn should_revalidate(&self) -> bool {
        let now = Date::now() as u64;
        let last = self.last_revalidate_ms.load(Ordering::Relaxed);
        now.saturating_sub(last) >= REVALIDATE_DEBOUNCE_MS
    }

    pub fn mark_revalidated(&self) {
        self.last_revalidate_ms
            .store(Date::now() as u64, Ordering::Relaxed);
    }
}

#[derive(Clone, Debug)]
pub struct CachedShardEntry {
    pub payload: ShardDataPayload,
    pub nar_lookup: HashMap<String, NarDigest>,
    pub blob_digest: String,
    pub expires_at: f64,
}

/// 一个读取目标独占索引、分片和健康状态，进行中的请求始终持有原目标。
pub struct WorkerState {
    pub mem_baseline_cache: ArcSwapOption<CachedBaselineEntry>,
    pub mem_shard_cache: SccHashMap<u16, Arc<CachedShardEntry>>,
    pub remote_status: ArcSwap<RemoteHealthState>,
}

impl WorkerState {
    pub fn new() -> Self {
        Self {
            mem_baseline_cache: ArcSwapOption::from(None),
            mem_shard_cache: SccHashMap::new(),
            remote_status: ArcSwap::from_pointee(RemoteHealthState::default()),
        }
    }

    /// 更新远端 GHCR 健康度状态
    pub fn set_remote_status(&self, connected: bool, error: Option<String>) {
        self.remote_status.store(Arc::new(RemoteHealthState {
            connected,
            last_error: error,
            last_updated_ms: Date::now(),
        }));
    }

    /// 清空所有 L1 内存缓存
    pub fn clear_l1_caches(&self) {
        self.mem_baseline_cache.store(None);
        self.mem_shard_cache.clear_sync();
    }
}
