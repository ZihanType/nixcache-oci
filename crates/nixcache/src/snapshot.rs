//! 发布与回收共用同一个快照。所有不可变层就绪后，一次替换生产标签。
use std::{
    collections::{HashMap, HashSet},
    env,
};

use futures_util::{StreamExt, stream};
use nixcache_core::{
    CacheIndexRoot, IndexEntry, ShardDataPayload, ShardDescriptor, StoreHash, UploadLedger,
    partition_entries_by_shard, timestamp::precise_offset,
};
use nixcache_ghcr::{OciClient, OciImageManifest, OciTransport};
use time::UtcDateTime;

use crate::{
    BuilderError, options::DEFAULT_BASELINE_TAG as BASELINE_TAG, progress::Progress,
    retention::invalid,
};

// 小批并发元数据操作；不复制已有 NAR 字节，也不并发修改顶层索引。
pub(crate) const METADATA_CONCURRENCY: usize = 8;

pub(crate) struct Snapshot {
    pub(crate) digest: String,
    pub(crate) index: OciImageManifest,
    pub(crate) root: CacheIndexRoot,
    pub(crate) entries: HashMap<StoreHash, IndexEntry>,
}

/// 初始化重跑和日常捕获都必须验证已提交账本，合法空索引也不能重建。
pub(crate) async fn committed_root<T: OciTransport + Clone>(
    oci: &OciClient<T>,
) -> Result<Option<CacheIndexRoot>, BuilderError> {
    let indexes = oci.indexes();
    let Some((manifest, _)) = indexes.get_image_manifest(BASELINE_TAG).await? else {
        return Ok(None);
    };
    let root = indexes
        .decode_root_manifest(&manifest, BASELINE_TAG)
        .await?;
    oci.retention()
        .read_ledger(&manifest)
        .await?
        .ok_or_else(|| invalid("missing upload ledger"))?;
    Ok(Some(root))
}

pub(crate) async fn load_entries<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    root: &CacheIndexRoot,
    progress: &Progress,
) -> Result<HashMap<StoreHash, IndexEntry>, BuilderError> {
    let total = root.shards.iter().filter(|s| !s.is_empty()).count();
    let payloads = progress
        .collect(
            "读取全局分片",
            total,
            stream::iter(root.shards.iter().filter(|s| !s.is_empty()))
                .map(|shard| async move { oci.indexes().get_shard_data(shard).await })
                .buffer_unordered(METADATA_CONCURRENCY),
        )
        .await?;
    Ok(payloads.into_iter().flat_map(|p| p.entries).collect())
}

impl Snapshot {
    pub(crate) async fn load<T: OciTransport + Clone>(
        oci: &OciClient<T>,
        tag: &str,
        progress: &Progress,
    ) -> Result<Self, BuilderError> {
        let (index, digest) = progress
            .wait("读取全局生产索引", oci.indexes().get_image_manifest(tag))
            .await?
            .ok_or_else(|| {
                if tag.starts_with("sha256:") {
                    invalid("原生产快照已过期，不能改验最新标签")
                } else {
                    invalid("missing global cache index")
                }
            })?;
        let root = progress
            .wait(
                "解码生产索引",
                oci.indexes().decode_root_manifest(&index, tag),
            )
            .await?;
        let entries = load_entries(oci, &root, progress).await?;
        Ok(Self {
            digest,
            root,
            index,
            entries,
        })
    }

    pub(crate) fn all_entries(&self) -> Vec<(StoreHash, IndexEntry)> {
        self.entries
            .iter()
            .map(|(h, e)| (h.clone(), e.clone()))
            .collect()
    }

    pub(crate) async fn publish<T: OciTransport + Clone>(
        &mut self,
        oci: &OciClient<T>,
        tag: &str,
        ledger: &mut UploadLedger,
        observed: Option<&HashSet<StoreHash>>,
        progress: &Progress,
    ) -> Result<(), BuilderError> {
        let body = self.prepare(oci, tag, ledger, observed, progress).await?;
        progress
            .wait(
                "提交全局索引和账本",
                oci.indexes().commit_prepared(tag, &body),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn prepare<T: OciTransport + Clone>(
        &mut self,
        oci: &OciClient<T>,
        tag: &str,
        ledger: &mut UploadLedger,
        observed: Option<&HashSet<StoreHash>>,
        progress: &Progress,
    ) -> Result<String, BuilderError> {
        let mut desired = partition_entries_by_shard(self.entries.clone());
        let mut changes = Vec::new();
        for shard in &self.root.shards {
            let sid = shard.shard_id;
            if let Some(entries) = desired.remove(&sid) {
                let payload = ShardDataPayload::with_entries(sid, entries)?;
                if payload.compute_merkle_hash()? != shard.merkle_hash {
                    changes.push((sid, Some(payload)));
                }
            } else if !shard.is_empty() {
                changes.push((sid, None));
            }
        }
        let updates = progress
            .collect(
                "写入变更分片",
                changes.len(),
                stream::iter(changes)
                    .map(|(sid, payload)| async move {
                        let mut descriptor = ShardDescriptor::empty(sid)?;
                        if let Some(payload) = payload {
                            let (digest, compressed, uncompressed) =
                                oci.indexes().push_shard_data(&payload).await?;
                            descriptor.blob_digest = digest;
                            descriptor.compressed_size = compressed;
                            descriptor.uncompressed_size = uncompressed;
                            descriptor.entry_count = payload.len();
                            descriptor.merkle_hash = payload.compute_merkle_hash()?;
                        }
                        Ok::<_, BuilderError>(descriptor)
                    })
                    .buffer_unordered(METADATA_CONCURRENCY),
            )
            .await?;
        if !updates.is_empty() {
            for descriptor in updates {
                let id = descriptor.shard_id as usize;
                self.root.shards[id] = descriptor;
            }
            self.root.recalculate_merkle_root()?;
            self.root.generated = precise_offset(UtcDateTime::now());
            self.root.last_promoted_run =
                env::var("GITHUB_RUN_ID").ok().and_then(|v| v.parse().ok());
        }
        if let Some(observed) = observed {
            ledger.refresh_closure(&self.all_entries(), observed, UtcDateTime::now())?;
        }
        let digest = progress
            .wait("写入上传时间账本", oci.retention().write_ledger(ledger))
            .await?;
        Ok(progress
            .wait(
                "冻结生产清单",
                oci.indexes().prepare(tag, &self.root, &digest),
            )
            .await?)
    }
}
