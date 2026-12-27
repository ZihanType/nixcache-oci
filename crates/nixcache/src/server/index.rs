use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use nixcache_core::{
    CacheIndexRoot, IndexEntry, NarDigest, ShardDataPayload, ShardDescriptor, StoreHash,
    build_nar_lookup_map, diff_shard_descriptors, lookup::NarRequest,
};
use nixcache_ghcr::{
    CacheLayerMediaType, ContentDigest, DEFAULT_ZSTD_COMPRESSION_LEVEL, GHCR_HOST, IndexCodec,
    OciClient, OciError, RegistryCredentials, ReqwestTransport, TransportError,
    create_tokio_reqwest_client,
};
use scc::HashMap as SccHashMap;
use tokio::{fs, sync::Mutex};
use tracing::{error, info};

use crate::{
    options::{DEFAULT_BASELINE_TAG, DEFAULT_BASELINE_TTL, DEFAULT_UPSTREAM_CACHE},
    server::{error::ProxyIndexError, live::LiveIndex},
};

#[derive(Clone, Debug)]
pub struct CascadingProxyConfig {
    pub repo: String,
    pub registry: String,
    pub baseline_tag: String,
    pub upstream_caches: Vec<String>,
    pub baseline_ttl: Duration,
    pub index_dir: PathBuf,
}

impl Default for CascadingProxyConfig {
    fn default() -> Self {
        Self {
            repo: String::new(),
            registry: GHCR_HOST.to_string(),
            baseline_tag: DEFAULT_BASELINE_TAG.to_string(),
            upstream_caches: vec![DEFAULT_UPSTREAM_CACHE.to_string()],
            baseline_ttl: Duration::from_secs(DEFAULT_BASELINE_TTL),
            index_dir: PathBuf::from("/tmp"),
        }
    }
}

impl CascadingProxyConfig {
    // 同一目录可用于多个命名空间和标签。标签不直接拼入文件名，避免路径歧义。
    fn backup_path(&self) -> PathBuf {
        let target = format!("{}\n{}\n{}", self.registry, self.repo, self.baseline_tag);
        let key = ContentDigest::from_bytes(target.as_bytes());
        self.index_dir.join(format!(
            "cache-index-v10-{}.msgpack.zst",
            key.as_str().replace(':', "-")
        ))
    }
}

#[derive(Clone, Debug, Default)]
pub struct StatusEntryCounts {
    pub baseline_entries: usize,
    pub total_unique_entries: usize,
}

#[derive(Clone, Debug, Default)]
struct RemoteStatus {
    connected: bool,
    error: Option<String>,
}

/// 生产基线分片元数据缓存模型
#[derive(Clone, Debug)]
pub struct CachedBaseline {
    pub root: CacheIndexRoot,
    offline: bool,
}

impl CachedBaseline {
    pub fn new(root: CacheIndexRoot) -> Self {
        Self {
            root,
            offline: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CachedBaselineEntry {
    pub baseline: Arc<CachedBaseline>,
    pub expires_at: Instant,
}

#[derive(Clone, Debug)]
pub struct ShardCacheEntry {
    pub payload: Arc<ShardDataPayload>,
    pub nar_lookup: Arc<HashMap<String, NarDigest>>,
    pub blob_digest: String,
    pub expires_at: Instant,
}

#[derive(Clone)]
pub struct CacheIndex {
    pub(super) live: Option<Arc<LiveIndex>>,
    config: CascadingProxyConfig,
    oci_client: OciClient<ReqwestTransport>,
    baseline_cache: Arc<SccHashMap<String, CachedBaselineEntry>>,
    refresh: Arc<Mutex<()>>,
    // Tier 1: 二级分片缓存 (key 为 shard_id 0..31)
    shard_cache: Arc<SccHashMap<u16, ShardCacheEntry>>,
    // 远端连接与错误状态 (RCU 无锁指针替换)
    remote_status: Arc<ArcSwap<RemoteStatus>>,
}

impl CacheIndex {
    pub fn with_config(
        config: CascadingProxyConfig,
        credentials: impl Into<RegistryCredentials>,
    ) -> Result<Self, ProxyIndexError> {
        let oci_client = create_tokio_reqwest_client(
            &config.registry,
            &config.repo,
            credentials,
            false,
            Default::default(),
        )?;

        Ok(Self {
            live: None,
            config,
            oci_client,
            baseline_cache: Arc::new(SccHashMap::new()),
            refresh: Arc::new(Mutex::new(())),
            shard_cache: Arc::new(SccHashMap::new()),
            remote_status: Arc::new(ArcSwap::from_pointee(RemoteStatus::default())),
        })
    }

    pub fn config(&self) -> &CascadingProxyConfig {
        &self.config
    }

    pub fn registry(&self) -> &str {
        &self.config.registry
    }

    pub fn upstream_caches(&self) -> &[String] {
        &self.config.upstream_caches
    }

    #[inline]
    pub fn remote_status(&self) -> (bool, Option<String>) {
        let guard = self.remote_status.load();
        (guard.connected, guard.error.clone())
    }

    #[inline]
    pub fn set_remote_status(&self, connected: bool, error: Option<String>) {
        self.remote_status
            .store(Arc::new(RemoteStatus { connected, error }));
    }

    /// 按需拉取或获取单个分片数据 (通过 LRU/SccHashMap 缓存)
    pub async fn get_shard_data(
        &self,
        shard_desc: &ShardDescriptor,
    ) -> Result<Arc<ShardDataPayload>, ProxyIndexError> {
        let shard_id = shard_desc.shard_id;
        let blob_digest = &shard_desc.blob_digest;
        if let Some(cached) = self.shard_cache.read_sync(&shard_id, |_, v| v.clone())
            && cached.blob_digest == blob_digest.as_str()
            && cached.expires_at > Instant::now()
        {
            return Ok(cached.payload);
        }

        if blob_digest.is_empty() {
            return Err(ProxyIndexError::Integrity);
        }

        match self.oci_client.indexes().get_shard_data(shard_desc).await {
            Ok(payload) => {
                self.set_remote_status(true, None);
                let nar_map = build_nar_lookup_map(&payload.entries);
                let arc_payload = Arc::new(payload);
                let _ = self.shard_cache.upsert_sync(
                    shard_id,
                    ShardCacheEntry {
                        payload: arc_payload.clone(),
                        nar_lookup: Arc::new(nar_map),
                        blob_digest: blob_digest.to_string(),
                        expires_at: Instant::now() + self.config.baseline_ttl,
                    },
                );
                Ok(arc_payload)
            }
            Err(error) => {
                error!("无法读取 GHCR 分片 {shard_id}");
                self.set_remote_status(false, Some(format!("GHCR shard {shard_id} unavailable")));
                Err(ProxyIndexError::from_read(&error))
            }
        }
    }

    /// 只有当前全局索引确认路径不存在时，代理才能继续查询上游。
    pub async fn lookup(&self, store_hash: &str) -> Result<Option<IndexEntry>, ProxyIndexError> {
        let Ok(hash) = StoreHash::parse(store_hash) else {
            return Ok(None);
        };
        if let Some(live) = &self.live {
            let result = live.lookup(hash).await;
            self.set_remote_status(
                result.is_ok(),
                result.as_ref().err().map(ToString::to_string),
            );
            return result;
        }
        let baseline = self.get_baseline_data().await?;
        let descriptor = baseline
            .root
            .find_shard(&hash)
            .ok_or(ProxyIndexError::Integrity)?;
        if !descriptor.is_empty() {
            let payload = self.get_shard_data(descriptor).await?;
            if let Some(entry) = payload.entries.get(&hash) {
                return Ok(Some(entry.clone()));
            }
        }
        if baseline.offline {
            return Err(ProxyIndexError::Unavailable);
        }
        Ok(None)
    }

    pub async fn find_nar(
        &self,
        nar_basename: &str,
    ) -> Result<Option<(NarDigest, Option<u64>)>, ProxyIndexError> {
        let request = NarRequest::new(nar_basename);
        if let Some(hash) = request.hash() {
            return Ok(self.lookup(hash.as_str()).await?.and_then(|entry| {
                let size = entry.narinfo_meta.file_size;
                request.resolve(entry).map(|digest| (digest, size))
            }));
        }
        if self.live.is_some() {
            return Ok(None);
        }
        let baseline = self.get_baseline_data().await?;
        let mut found_digest = None;
        self.shard_cache.iter_sync(|id, entry| {
            if entry.expires_at > Instant::now()
                && let Some(digest) =
                    request.cached(&baseline.root, *id, &entry.blob_digest, &entry.nar_lookup)
            {
                found_digest = Some(digest);
                return false;
            }
            true
        });
        if found_digest.is_none() && baseline.offline {
            return Err(ProxyIndexError::Unavailable);
        }
        Ok(found_digest.map(|digest| (digest, None)))
    }

    /// 获取有效的签名公钥 (从基线根索引中读取)
    pub async fn get_public_key(&self) -> Result<Option<String>, ProxyIndexError> {
        if let Some(live) = &self.live {
            return Ok(Some(live.key.clone()));
        }
        let baseline = self.get_baseline_data().await?;
        Ok((!baseline.root.public_key.is_empty()).then(|| baseline.root.public_key.clone()))
    }

    /// 获取各层级的条目统计信息
    pub async fn get_entry_counts(&self) -> StatusEntryCounts {
        if let Some(live) = &self.live {
            return StatusEntryCounts {
                baseline_entries: live.baseline.len(),
                total_unique_entries: live.len(),
            };
        }
        let count = self
            .baseline_cache
            .read_sync(&self.config.baseline_tag, |_, v| {
                v.baseline.root.total_entries()
            })
            .unwrap_or(0);
        StatusEntryCounts {
            baseline_entries: count,
            total_unique_entries: count,
        }
    }

    /// 获取生产基线全局分片索引 (Schema v10 Root)
    pub async fn get_baseline_data(&self) -> Result<Arc<CachedBaseline>, ProxyIndexError> {
        let tag = &self.config.baseline_tag;
        let cache_key = tag.clone();

        if let Some(entry) = self.baseline_cache.read_sync(&cache_key, |_, v| v.clone())
            && entry.expires_at > Instant::now()
        {
            return Ok(entry.baseline);
        }

        // 递归下载会并发查询许多路径。只允许一个请求刷新根索引及同一份磁盘备份。
        let _refresh = self.refresh.lock().await;
        if let Some(entry) = self.baseline_cache.read_sync(&cache_key, |_, v| v.clone())
            && entry.expires_at > Instant::now()
        {
            return Ok(entry.baseline);
        }
        let mut fetched_baseline = None;

        match self.oci_client.indexes().get_sharded_root(tag).await {
            Ok(Some((root_data, _manifest_digest))) => {
                self.set_remote_status(true, None);

                // 增量失效发生变更的分片
                if let Some(old_entry) = self.baseline_cache.read_sync(&cache_key, |_, v| v.clone())
                    && old_entry.baseline.root.merkle_root != root_data.merkle_root
                {
                    let changed =
                        diff_shard_descriptors(&old_entry.baseline.root.shards, &root_data.shards)
                            .unwrap_or_else(|_| {
                                error!("无法核对索引分片更新");
                                Vec::new()
                            });
                    for sid in changed {
                        let _ = self.shard_cache.remove_sync(&sid);
                    }
                }

                // 仅备份经过校验的全局索引
                let file_path = self.config.backup_path();
                if let Some(parent) = file_path.parent() {
                    let _ = fs::create_dir_all(parent).await;
                }

                if let Ok(bytes) =
                    IndexCodec::encode_zstd(&root_data, DEFAULT_ZSTD_COMPRESSION_LEVEL)
                {
                    if fs::write(&file_path, &bytes).await.is_err() {
                        error!("无法保存本地索引备份");
                    } else {
                        info!("已保存本地索引备份");
                    }
                }

                fetched_baseline = Some(CachedBaseline::new(root_data));
            }
            Ok(None) => {
                self.set_remote_status(false, Some("cache-index unavailable".into()));
                return Err(ProxyIndexError::Unavailable);
            }
            Err(e) => {
                // 仅在网络中断时使用离线备份。权限失败、格式冲突及校验错误必须停止。
                self.set_remote_status(false, Some("GHCR index unavailable".into()));
                if !matches!(
                    e,
                    OciError::Transport(
                        TransportError::ConnectionFailed { .. } | TransportError::Timeout { .. }
                    )
                ) {
                    return Err(ProxyIndexError::from_read(&e));
                }
            }
        }

        let result = if let Some(baseline) = fetched_baseline {
            Arc::new(baseline)
        } else {
            let bytes = fs::read(self.config.backup_path())
                .await
                .map_err(|_| ProxyIndexError::Unavailable)?;
            let decoded = IndexCodec::decode_zstd::<CacheIndexRoot>(
                &bytes,
                CacheLayerMediaType::ROOT_INDEX_V10_ZSTD,
                self.oci_client.limits().max_index_uncompressed_bytes(),
            )?;
            decoded.value.validate_for(
                &self.config.repo,
                &self.config.registry,
                self.oci_client.limits(),
            )?;
            Arc::new(CachedBaseline {
                root: decoded.value,
                offline: true,
            })
        };
        let _ = self.baseline_cache.upsert_sync(
            cache_key,
            CachedBaselineEntry {
                baseline: result.clone(),
                expires_at: Instant::now() + self.config.baseline_ttl,
            },
        );
        Ok(result)
    }

    /// 强制刷新所有层级的索引
    pub async fn force_refresh(&self) -> Result<usize, ProxyIndexError> {
        if let Some(live) = &self.live {
            let result = live.refresh().await;
            self.set_remote_status(
                result.is_ok(),
                result.as_ref().err().map(ToString::to_string),
            );
            return result;
        }
        let _ = self.baseline_cache.remove_sync(&self.config.baseline_tag);
        self.shard_cache.clear_sync();
        let baseline = self.get_baseline_data().await?;
        if baseline.offline {
            return Err(ProxyIndexError::Unavailable);
        }
        Ok(baseline.root.total_entries())
    }

    #[cfg(test)]
    pub async fn update_sharded_baseline_in_memory(
        &self,
        mut root: CacheIndexRoot,
        shards: Vec<ShardDataPayload>,
    ) {
        use nixcache_core::ShardDescriptor;
        use nixcache_ghcr::codec::encode_metadata;

        let cache_key = self.config.baseline_tag.clone();

        for shard in &shards {
            let encoded = IndexCodec::encode_zstd(shard, DEFAULT_ZSTD_COMPRESSION_LEVEL)
                .expect("test shard encoding should succeed");
            let uncompressed_size = encode_metadata(shard)
                .expect("test shard serialization should succeed")
                .len() as u64;
            let shard_desc = ShardDescriptor::new(
                shard.shard_id,
                ContentDigest::from_bytes(&encoded).to_string(),
                encoded.len() as u64,
                uncompressed_size,
                shard.entries.len(),
                shard
                    .compute_merkle_hash()
                    .expect("test shard hash should succeed"),
            )
            .expect("test descriptor should be valid");
            let shard_blob_digest = shard_desc.blob_digest.clone();
            if let Some(d) = root.find_shard_by_id_mut(shard.shard_id) {
                *d = shard_desc;
            }
            let nar_map = build_nar_lookup_map(&shard.entries);
            let _ = self.shard_cache.upsert_sync(
                shard.shard_id,
                ShardCacheEntry {
                    payload: Arc::new(shard.clone()),
                    nar_lookup: Arc::new(nar_map),
                    blob_digest: shard_blob_digest,
                    expires_at: Instant::now() + Duration::from_secs(3600),
                },
            );
        }

        root.recalculate_merkle_root()
            .expect("test baseline root should recalculate");
        root.validate_for(
            &self.config.repo,
            &self.config.registry,
            self.oci_client.limits(),
        )
        .expect("test baseline root should pass validation");

        let baseline = Arc::new(CachedBaseline::new(root));
        let _ = self.baseline_cache.upsert_sync(
            cache_key,
            CachedBaselineEntry {
                baseline,
                expires_at: Instant::now() + Duration::from_secs(3600),
            },
        );
        self.set_remote_status(true, None);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nixcache_core::{
        CacheIndexRoot, IndexEntry, NarDigest, NarInfoMeta, ShardDataPayload, StoreHash,
        SystemArch, calculate_shard_id,
    };
    use tokio::fs;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use super::{
        CacheIndex, CascadingProxyConfig, DEFAULT_ZSTD_COMPRESSION_LEVEL, IndexCodec,
        ProxyIndexError,
    };

    #[tokio::test]
    async fn global_index_resolves_store_paths_and_archive_names() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config = CascadingProxyConfig {
            repo: "test/repo".to_string(),
            registry: "ghcr.io".to_string(),
            baseline_tag: "cache-index".to_string(),
            upstream_caches: vec![],
            baseline_ttl: Duration::from_secs(60),
            index_dir: temp_dir.path().to_path_buf(),
        };

        let index = CacheIndex::with_config(config, "").unwrap();

        let hash_base = StoreHash::parse("00000000000000000000000000000001").unwrap();

        // 1. 设置 Tier 1 Baseline 分片产物
        let baseline_entry = IndexEntry {
            name: "pkg-baseline".to_string(),
            system: Some(SystemArch::X86_64Linux),
            narinfo_meta: NarInfoMeta {
                store_path: format!("/nix/store/{}-pkg", hash_base),
                nar_basename: format!("{}-hash-base.nar.xz", hash_base),
                nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .to_string(),
                ..Default::default()
            },
            nar_digest: NarDigest::new_sha256(
                "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
            )
            .unwrap(),
            nar_size: 100,
            added: "2026-08-29T00:00:00Z".to_string(),
            origin: None,
        };
        let mut base_root = CacheIndexRoot::new("test/repo", "ghcr.io");
        base_root.public_key = "base-pubkey:AAA=".to_string();
        let shard_id = calculate_shard_id(&hash_base);
        let mut shard_payload = ShardDataPayload::new(shard_id).unwrap();
        shard_payload
            .entries
            .insert(hash_base.clone(), baseline_entry);

        index
            .update_sharded_baseline_in_memory(base_root, vec![shard_payload])
            .await;

        let e_base = index
            .lookup("00000000000000000000000000000001")
            .await
            .unwrap()
            .expect("Must find in Tier 1");
        assert_eq!(e_base.name, "pkg-baseline");

        assert!(
            index
                .lookup("00000000000000000000000000000004")
                .await
                .unwrap()
                .is_none()
        );

        // 4. 验证 NAR Digest 解析 (O(1))
        assert_eq!(
            index
                .find_nar(&format!("{}-hash-base.nar.xz", hash_base))
                .await
                .unwrap()
                .map(|(digest, _)| digest),
            Some(
                NarDigest::new_sha256(
                    "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                )
                .unwrap()
            )
        );

        // 5. 验证 Public Key
        let pubkey = index.get_public_key().await.unwrap();
        assert_eq!(pubkey, Some("base-pubkey:AAA=".to_string()));

        // 6. 验证条目总数统计
        let counts = index.get_entry_counts().await;
        assert_eq!(counts.baseline_entries, 1);
        assert_eq!(counts.total_unique_entries, 1);
    }

    #[tokio::test]
    async fn offline_backup_cannot_hide_permission_or_index_errors() {
        let server = MockServer::start().await;
        let temp_dir = tempfile::tempdir().unwrap();
        let config = CascadingProxyConfig {
            repo: "test/repo".into(),
            registry: server.address().to_string(),
            index_dir: temp_dir.path().to_path_buf(),
            ..Default::default()
        };
        let root = CacheIndexRoot::new(&config.repo, &config.registry);
        let backup = IndexCodec::encode_zstd(&root, DEFAULT_ZSTD_COMPRESSION_LEVEL).unwrap();
        fs::write(config.backup_path(), &backup).await.unwrap();
        let index = CacheIndex::with_config(config, "").unwrap();
        for status in [403, 404, 200] {
            // 成功状态搭配损坏清单，验证解码失败时也不会读旧副本。
            let _mock = Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status).set_body_string("invalid manifest"))
                .expect(1)
                .mount_as_scoped(&server)
                .await;
            let error = index.get_baseline_data().await.unwrap_err();
            assert_eq!(matches!(error, ProxyIndexError::Integrity), status == 200);
        }
    }

    #[tokio::test]
    async fn test_proxy_index_backup_zstd_disk_roundtrip() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config = CascadingProxyConfig {
            repo: "test/repo".to_string(),
            // 使用不可达的回环端口触发离线备份读取。
            registry: "127.0.0.1:9".to_string(),
            baseline_tag: "cache-index".to_string(),
            upstream_caches: vec![],
            baseline_ttl: Duration::from_secs(60),
            index_dir: temp_dir.path().to_path_buf(),
        };

        let mut root_data = CacheIndexRoot::new("test/repo", "127.0.0.1:9");
        root_data.public_key = "backup-pubkey:CCC=".to_string();

        // 预先写入当前目标的压缩根索引，其他标签不能读取此备份。
        let backup_file = config.backup_path();
        let mut other = config.clone();
        other.baseline_tag = "other".into();
        assert_ne!(other.backup_path(), backup_file);
        let compressed = IndexCodec::encode_zstd(&root_data, DEFAULT_ZSTD_COMPRESSION_LEVEL)
            .expect("Compression should succeed");
        fs::write(&backup_file, &compressed).await.unwrap();

        let index = CacheIndex::with_config(config, "").unwrap();
        let baseline = index.get_baseline_data().await.unwrap();

        assert_eq!(baseline.root.public_key, "backup-pubkey:CCC=");
        assert_eq!(
            index.get_public_key().await.unwrap(),
            Some("backup-pubkey:CCC=".to_string())
        );
    }
}
