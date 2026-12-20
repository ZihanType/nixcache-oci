use std::sync::Arc;

use futures_util::future::join_all;
use nixcache_core::{
    IndexEntry, NarDigest, ShardDescriptor, StoreHash, build_nar_lookup_map, calculate_shard_id,
    diff_shard_descriptors, extract_nar_basename,
};
use nixcache_ghcr::{ContentDigest, GHCR_HOST, OciClient};
use serde::{Deserialize, Serialize};
use worker::js_sys::Date;

use crate::{
    error::WorkerStoreError,
    state::{CachedBaselineEntry, CachedShardEntry, WorkerState},
    transport::WorkerFetchTransport,
};

pub type WorkerOciClient = OciClient<WorkerFetchTransport>;

// 递归查询常在数秒内集中到达。沿用模板的 30 秒窗口复用元数据，同时限制旧索引的存活时间。
pub(crate) const DEFAULT_INDEX_TTL_SECS: u64 = 30;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct RefreshResult {
    pub total_entries: usize,
    pub warmed_shards: usize,
}

#[derive(Clone, Debug)]
pub struct NarInfoLookupResult {
    pub narinfo_content: String,
    pub shard_id: Option<u16>,
    pub manifest_digest: Option<String>,
    pub self_healed: bool,
}

#[derive(Clone, Debug)]
pub struct WorkerProxyConfig {
    pub repo: String,
    pub baseline_tag: String,
    pub upstream_caches: Vec<String>,
    pub baseline_ttl_secs: u64,
}

impl Default for WorkerProxyConfig {
    fn default() -> Self {
        Self {
            repo: String::new(),
            baseline_tag: "cache-index".to_string(),
            upstream_caches: vec!["https://cache.nixos.org".to_string()],
            baseline_ttl_secs: DEFAULT_INDEX_TTL_SECS,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteStatus {
    pub remote_connected: bool,
    pub remote_error: Option<String>,
    pub registry: String,
    pub repo: String,
    pub baseline_tag: String,
    pub baseline_entries: usize,
    pub total_unique_entries: usize,
    pub index_entries: usize,
    pub index_ttl: u64,
    pub baseline_ttl: u64,
    pub upstream: Vec<String>,
    pub manifest_digest: String,
    pub generated: String,
}

pub struct CacheStore {
    oci_client: WorkerOciClient,
    config: WorkerProxyConfig,
    baseline_ttl_ms: f64,
    state: Arc<WorkerState>,
}

impl CacheStore {
    pub fn new(oci_client: WorkerOciClient, config: WorkerProxyConfig) -> Self {
        let baseline_ttl_ms = config.baseline_ttl_secs as f64 * 1000.0;
        Self {
            oci_client,
            state: WorkerState::for_target(
                &config.repo,
                &config.baseline_tag,
                config.baseline_ttl_secs,
            ),
            config,
            baseline_ttl_ms,
        }
    }

    pub fn config(&self) -> &WorkerProxyConfig {
        &self.config
    }

    pub fn oci_client(&self) -> &WorkerOciClient {
        &self.oci_client
    }

    /// 设置全局远端 GHCR 连通状态
    pub fn set_remote_status(&self, connected: bool, error: Option<String>) {
        self.state.set_remote_status(connected, error);
    }

    /// narinfo 与归档按同一 Store 哈希查找。跨实例下载时，旧索引中的缺失也要复查。
    async fn lookup_entry(
        &self,
        hash: &StoreHash,
    ) -> Result<Option<(IndexEntry, String, bool)>, WorkerStoreError> {
        let mut baseline = self.get_baseline_data().await?;
        for refreshed in [false, true] {
            let shard = baseline
                .root
                .find_shard(hash)
                .ok_or_else(|| WorkerStoreError::Core("missing shard descriptor".into()))?;
            if !shard.is_empty()
                && let Some(entry) = self.get_shard_data(shard).await?.payload.entries.get(hash)
            {
                return Ok(Some((
                    entry.clone(),
                    baseline.manifest_digest.clone(),
                    refreshed,
                )));
            }
            if refreshed || !baseline.should_revalidate() {
                break;
            }
            let remote = self
                .oci_client
                .manifests()
                .head(&self.config.baseline_tag)
                .await?
                .ok_or_else(|| WorkerStoreError::Core("cache-index unavailable".into()))?;
            ContentDigest::parse(&remote)?;
            if remote == baseline.manifest_digest {
                baseline.mark_revalidated();
                break;
            }
            baseline = self.refresh_baseline_from_ghcr().await?;
        }
        Ok(None)
    }

    pub async fn lookup_narinfo(
        &self,
        hash: &StoreHash,
    ) -> Result<Option<NarInfoLookupResult>, WorkerStoreError> {
        Ok(self
            .lookup_entry(hash)
            .await?
            .map(|(entry, digest, self_healed)| NarInfoLookupResult {
                narinfo_content: entry.to_narinfo_string(),
                shard_id: Some(calculate_shard_id(hash)),
                manifest_digest: Some(digest),
                self_healed,
            }))
    }

    pub async fn lookup_nar_digest(
        &self,
        nar_basename: &str,
    ) -> Result<Option<NarDigest>, WorkerStoreError> {
        let normalized = extract_nar_basename(nar_basename);
        if let Some(hash) = normalized.get(..32).and_then(|s| StoreHash::parse(s).ok()) {
            return Ok(self
                .lookup_entry(&hash)
                .await?
                .filter(|(entry, _, _)| entry.nar_basename() == normalized)
                .map(|(entry, _, _)| entry.nar_digest));
        }

        // 非标准归档名只能在当前索引中仍然有效的分片里反查。
        let baseline = self.get_baseline_data().await?;
        let now = Date::now();
        let mut found_digest = None;
        self.state.mem_shard_cache.iter_sync(|shard_id, entry| {
            if now < entry.expires_at
                && let Some(shard) = baseline.root.find_shard_by_id(*shard_id)
                && shard.blob_digest == entry.blob_digest
                && let Some(digest) = entry.nar_lookup.get(normalized)
            {
                found_digest = Some(digest.clone());
                return false;
            }
            true
        });
        Ok(found_digest)
    }

    pub async fn get_public_key(&self) -> Result<Option<String>, WorkerStoreError> {
        let baseline = self.get_baseline_data().await?;
        Ok((!baseline.root.public_key.is_empty()).then(|| baseline.root.public_key.clone()))
    }

    async fn get_shard_data(
        &self,
        shard_desc: &ShardDescriptor,
    ) -> Result<Arc<CachedShardEntry>, WorkerStoreError> {
        let shard_id = shard_desc.shard_id;
        let now = Date::now();
        if let Some(cached) = self
            .state
            .mem_shard_cache
            .read_sync(&shard_id, |_, v| v.clone())
            && cached.blob_digest == shard_desc.blob_digest
            && now < cached.expires_at
        {
            return Ok(cached);
        }

        let payload = self
            .oci_client
            .indexes()
            .get_shard_data(shard_desc)
            .await
            .map_err(|_| self.unavailable("GHCR shard unavailable"))?;
        self.set_remote_status(true, None);
        let entry = Arc::new(CachedShardEntry {
            nar_lookup: build_nar_lookup_map(&payload.entries),
            payload,
            blob_digest: shard_desc.blob_digest.clone(),
            expires_at: now + self.baseline_ttl_ms,
        });
        let _ = self
            .state
            .mem_shard_cache
            .upsert_sync(shard_id, entry.clone());
        Ok(entry)
    }

    // 传输错误可能包含临时签名地址。状态和刷新结果只能保存固定的阶段说明。
    fn unavailable(&self, message: &'static str) -> WorkerStoreError {
        self.set_remote_status(false, Some(message.into()));
        WorkerStoreError::Oci(message.into())
    }

    async fn get_baseline_data(&self) -> Result<Arc<CachedBaselineEntry>, WorkerStoreError> {
        if let Some(cached) = self.state.mem_baseline_cache.load_full()
            && Date::now() < cached.expires_at
        {
            return Ok(cached);
        }
        self.refresh_baseline_from_ghcr().await
    }

    async fn refresh_baseline_from_ghcr(
        &self,
    ) -> Result<Arc<CachedBaselineEntry>, WorkerStoreError> {
        let now = Date::now();
        let (root, manifest_digest) = self
            .oci_client
            .indexes()
            .get_sharded_root(&self.config.baseline_tag)
            .await
            .map_err(|_| self.unavailable("GHCR index unavailable"))?
            .ok_or_else(|| self.unavailable("cache-index unavailable"))?;
        if let Some(previous) = self.state.mem_baseline_cache.load_full()
            && previous.root.merkle_root != root.merkle_root
        {
            for id in diff_shard_descriptors(&previous.root.shards, &root.shards)? {
                self.state.mem_shard_cache.remove_sync(&id);
            }
        }

        let baseline = Arc::new(CachedBaselineEntry {
            root,
            manifest_digest,
            expires_at: now + self.baseline_ttl_ms,
            last_revalidate_ms: Default::default(),
        });
        self.set_remote_status(true, None);
        self.state.mem_baseline_cache.store(Some(baseline.clone()));
        Ok(baseline)
    }

    /// 强制刷新所有层级的索引并主动预热变更分片
    pub async fn force_refresh(&self) -> Result<RefreshResult, WorkerStoreError> {
        let mut errors = Vec::new();

        // 1. 获取旧的分片列表以供后续 diff 对比
        let old_shards = if let Some(cached) = self.state.mem_baseline_cache.load_full() {
            cached.root.shards.clone()
        } else {
            Vec::new()
        };

        self.state.clear_l1_caches();

        let current = self.refresh_baseline_from_ghcr().await?;
        let baseline = &current.root;

        // 2. 比对变动分片并主动预热 (Active Shard Warm-Up)
        let changed_shard_ids = if old_shards.is_empty() {
            Vec::new()
        } else {
            diff_shard_descriptors(&old_shards, &baseline.shards)?
        };
        let mut warm_up_futures = Vec::new();
        for shard_id in changed_shard_ids {
            if let Some(shard_desc) = baseline.find_shard_by_id(shard_id)
                && !shard_desc.is_empty()
                && !shard_desc.blob_digest.is_empty()
            {
                let descriptor = shard_desc.clone();
                warm_up_futures.push(async move { self.get_shard_data(&descriptor).await });
            }
        }

        let warm_up_results = join_all(warm_up_futures).await;
        let mut warmed_shards = 0;
        for res in warm_up_results {
            match res {
                Ok(_) => warmed_shards += 1,
                Err(e) => errors.push(format!("Shard warmup failed: {}", e)),
            }
        }

        if errors.is_empty() {
            Ok(RefreshResult {
                total_entries: baseline.total_entries(),
                warmed_shards,
            })
        } else {
            Err(WorkerStoreError::AggregatedRefreshFailed { errors })
        }
    }

    /// 获取完整的状态元信息与各层级统计 (实时 RCU 远端连通度)
    pub async fn get_status(&self) -> RemoteStatus {
        let baseline_res = self.get_baseline_data().await;
        let (baseline_count, manifest_digest, generated) = match baseline_res {
            Ok(b) => (
                b.root.total_entries(),
                b.manifest_digest.clone(),
                b.root.generated.clone(),
            ),
            Err(_) => (0, String::new(), String::new()),
        };

        let remote_state = self.state.remote_status.load();
        let remote_connected = remote_state.connected;
        let remote_error = remote_state.last_error.clone();

        let total_unique = baseline_count;

        RemoteStatus {
            remote_connected,
            remote_error,
            registry: GHCR_HOST.into(),
            repo: self.config.repo.clone(),
            baseline_tag: self.config.baseline_tag.clone(),
            baseline_entries: baseline_count,
            total_unique_entries: total_unique,
            index_entries: total_unique,
            index_ttl: self.config.baseline_ttl_secs,
            baseline_ttl: self.config.baseline_ttl_secs,
            upstream: self.config.upstream_caches.clone(),
            manifest_digest,
            generated,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nixcache_core::{
        CacheIndexRoot, IndexEntry, NarDigest, NarInfoMeta, SCHEMA_VERSION_V10, ShardDataPayload,
        StoreHash, SystemArch, build_nar_lookup_map, diff_shard_descriptors,
    };

    use super::{RemoteStatus, WorkerProxyConfig};

    #[test]
    fn test_build_nar_lookup_map() {
        let mut entries = HashMap::new();
        let hash1 = StoreHash::parse("00000000000000000000000000000001").unwrap();
        let digest1 = NarDigest::new_sha256(
            "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
        )
        .unwrap();

        entries.insert(
            hash1.clone(),
            IndexEntry {
                name: "pkg1".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta {
                    store_path: format!("/nix/store/{}-pkg1", hash1),
                    nar_basename: "test.nar.xz".to_string(),
                    nar_hash:
                        "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                            .to_string(),
                    ..Default::default()
                },
                nar_digest: digest1.clone(),
                nar_size: 100,
                added: "2026-08-29T10:00:00Z".to_string(),
                origin: None,
            },
        );

        let map = build_nar_lookup_map(&entries);
        assert_eq!(map.get("test.nar.xz"), Some(&digest1));
    }

    #[test]
    fn test_remote_status_serialization() {
        let status = RemoteStatus {
            remote_connected: true,
            remote_error: None,
            registry: "ghcr.io".to_string(),
            repo: "test/repo".to_string(),
            baseline_tag: "cache-index-e2e".to_string(),
            baseline_entries: 3,
            total_unique_entries: 3,
            index_entries: 3,
            index_ttl: 300,
            baseline_ttl: 300,
            upstream: vec!["https://cache.nixos.org".to_string()],
            manifest_digest: "sha256:digest".to_string(),
            generated: "2026-08-29T10:00:00Z".to_string(),
        };

        let json = serde_json::to_string(&status).unwrap();
        let parsed: RemoteStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(status, parsed);
    }

    #[test]
    fn test_worker_proxy_config_default() {
        let config = WorkerProxyConfig::default();
        assert_eq!(config.baseline_tag, "cache-index");
        assert_eq!(config.baseline_ttl_secs, 30);
    }

    #[test]
    fn test_schema_v10_sharding_serialization() {
        let root = CacheIndexRoot::new("test/repo", "ghcr.io");
        assert_eq!(root.version, SCHEMA_VERSION_V10);
        assert_eq!(root.shards.len(), 32);

        let shard = ShardDataPayload::new(0).unwrap();
        assert_eq!(shard.version, SCHEMA_VERSION_V10);
    }

    #[test]
    fn test_merkle_diff_invalidation() {
        let root1 = CacheIndexRoot::new("test/repo", "ghcr.io");
        let mut root2 = root1.clone();

        root2.shards[0].blob_digest =
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        root2.shards[0].compressed_size = 1;
        root2.shards[0].uncompressed_size = 1;
        root2.shards[0].entry_count = 1;
        root2.shards[0].merkle_hash =
            "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string();
        root2.shards[5].blob_digest =
            "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        root2.shards[5].compressed_size = 1;
        root2.shards[5].uncompressed_size = 1;
        root2.shards[5].entry_count = 1;
        root2.shards[5].merkle_hash =
            "sha256:2222222222222222222222222222222222222222222222222222222222222222".to_string();

        let diff = diff_shard_descriptors(&root1.shards, &root2.shards).unwrap();
        assert_eq!(diff, vec![0, 5]);
    }
}
