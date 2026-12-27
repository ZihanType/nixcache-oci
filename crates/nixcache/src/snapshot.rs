//! 仅供独立验收读取指定的快照。禁止通过 GHCR 写入生产索引。
use std::collections::HashMap;

use futures_util::{StreamExt, stream};
use nixcache_core::{CacheIndexRoot, IndexEntry, StoreHash};
use nixcache_ghcr::{OciClient, OciImageManifest, OciTransport};

use crate::{BuilderError, progress::Progress, retention::invalid};

// 小批并发元数据操作；不复制已有 NAR 字节，也不并发修改顶层索引。
pub(crate) const METADATA_CONCURRENCY: usize = 8;

pub(crate) struct Snapshot {
    pub(crate) digest: String,
    pub(crate) index: OciImageManifest,
    pub(crate) root: CacheIndexRoot,
    pub(crate) entries: HashMap<StoreHash, IndexEntry>,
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
}
