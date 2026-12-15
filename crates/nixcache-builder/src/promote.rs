use std::{
    collections::{HashMap, HashSet},
    env,
    path::PathBuf,
};

use chrono::Utc;
use futures_util::future::try_join_all;
use nixcache_core::{
    CoreError, IndexEntry, NUM_SHARDS, SCHEMA_VERSION_V8, ShardDataPayload, ShardDescriptor,
    ShardedArchCacheIndexData, StoreHash, SystemArch, partition_entries_by_shard,
};
use nixcache_oci::{
    OciDescriptor, RegistryCredentials, UPLOAD_LEDGER_ANNOTATION, build_image_index,
};
use nixcache_oci_backend::create_tokio_reqwest_client;
use tokio::fs;
use tracing::info;

use crate::{
    error::BuilderError,
    progress::Progress,
    receipt::read_all,
    retention::{Snapshot, invalid},
    summary::write_promote_step_summary,
};

pub(crate) async fn collect_receipt_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, BuilderError> {
    let mut files = Vec::new();
    let mut dirs_to_visit = Vec::new();

    for p in paths {
        if p.is_dir() {
            dirs_to_visit.push(p.clone());
        } else if p.is_file() && p.extension().and_then(|ext| ext.to_str()) == Some("json") {
            files.push(p.clone());
        } else {
            return Err(invalid("missing or invalid receipt path"));
        }
    }

    while let Some(current_dir) = dirs_to_visit.pop() {
        let mut dir_entries = fs::read_dir(&current_dir).await?;
        while let Some(entry) = dir_entries.next_entry().await? {
            let file_path = entry.path();
            let file_type = entry.file_type().await?;
            if file_type.is_dir() {
                dirs_to_visit.push(file_path)
            } else if file_type.is_file() && file_path.extension().is_some_and(|ext| ext == "json")
            {
                files.push(file_path)
            }
        }
    }

    files.sort();
    files.dedup();
    Ok(files)
}

/// Promote: 汇聚多架构 Receipts，分架构局部压实 (Partial Shard Compaction)，并单写原子发布顶层 OCI Image Index
pub async fn run_promote(
    receipt_paths: &[PathBuf],
    repo: &str,
    registry: &str,
    target_tag: &str,
    credentials: impl Into<RegistryCredentials>,
) -> Result<(), BuilderError> {
    info!(
        "Promoting multi-arch cache to tag '{}' for repo: {}/{}",
        target_tag, registry, repo
    );

    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;

    let mut baseline = Snapshot::load(&oci, target_tag, &Progress::stdout()).await?;
    if baseline
        .index
        .annotations
        .as_ref()
        .is_some_and(|values| values.contains_key(UPLOAD_LEDGER_ANNOTATION))
    {
        return Err(CoreError::InvalidIndex {
            details: "upload ledger is active; promote requires --track-uploads".into(),
        }
        .into());
    }

    // 1. 准备待合并的数据集 (按系统架构分桶)
    let mut incoming_entries_by_sys: HashMap<SystemArch, HashMap<StoreHash, IndexEntry>> =
        HashMap::new();
    let mut incoming_roots_by_sys: HashMap<SystemArch, Vec<StoreHash>> = HashMap::new();
    let mut base_pub_key = String::new();

    for receipt in read_all(receipt_paths, &oci, &baseline).await? {
        base_pub_key = receipt.public_key.unwrap_or_default();
        incoming_entries_by_sys
            .entry(receipt.system)
            .or_default()
            .extend(receipt.new_entries);
        incoming_roots_by_sys
            .entry(receipt.system)
            .or_default()
            .extend(receipt.active_gc_roots);
    }

    let total_promoted_entries: usize = incoming_entries_by_sys.values().map(|e| e.len()).sum();
    let total_promoted_roots: usize = incoming_roots_by_sys.values().map(|r| r.len()).sum();

    if receipt_paths.is_empty() || (total_promoted_entries == 0 && total_promoted_roots == 0) {
        info!("No receipt entries or GC roots found to promote. Merging with existing baseline.");
    }

    // 2. 探查现存 Baseline 数据涉及的所有架构
    let mut target_systems: HashSet<SystemArch> = incoming_entries_by_sys.keys().copied().collect();
    target_systems.extend(incoming_roots_by_sys.keys().copied());

    target_systems.extend(baseline.arches.keys().copied());

    let mut target_systems_vec: Vec<SystemArch> = target_systems.into_iter().collect();
    target_systems_vec.sort();

    // 3. 为每个系统架构并发执行分片局部压实 (Partial Compaction) 并推送 Sub-Manifest
    let push_futures = target_systems_vec.into_iter().map(|sys| {
        let oci = oci.clone();
        let new_entries = incoming_entries_by_sys.remove(&sys).unwrap_or_default();
        let new_roots = incoming_roots_by_sys.remove(&sys).unwrap_or_default();
        let base_pub_key = base_pub_key.clone();
        let target_tag = target_tag.to_string();
        let arch = baseline.arches.remove(&sys);
        let (mut root_index, mut existing) = if let Some(arch) = arch {
            (arch.root, partition_entries_by_shard(arch.entries))
        } else {
            (
                ShardedArchCacheIndexData::new(sys, oci.repo(), oci.authority()),
                Default::default(),
            )
        };
        async move {
            if root_index.shards.len() != NUM_SHARDS {
                root_index.shards = (0..NUM_SHARDS as u16)
                    .map(ShardDescriptor::empty)
                    .collect::<Result<Vec<_>, _>>()?;
            }

            if !base_pub_key.is_empty() && root_index.public_key.is_empty() {
                root_index.public_key = base_pub_key.clone();
            }

            // 3.2 将新增条目按 1024 分片桶分区
            let mut partitioned_incoming = partition_entries_by_shard(new_entries);

            // 3.3 遍历 1024 个分片执行局部压实
            for shard_id in 0..NUM_SHARDS as u16 {
                if let Some(incoming_shard_entries) = partitioned_incoming.remove(&shard_id)
                    && !incoming_shard_entries.is_empty()
                {
                    let mut shard_payload = ShardDataPayload::with_entries(
                        shard_id,
                        existing.remove(&shard_id).unwrap_or_default(),
                    )?;
                    shard_payload.entries.extend(incoming_shard_entries);

                    let (new_blob_digest, comp_size, uncomp_size) =
                        oci.indexes().push_shard_data(&shard_payload).await?;

                    let desc = &mut root_index.shards[shard_id as usize];
                    desc.blob_digest = new_blob_digest;
                    desc.compressed_size = comp_size;
                    desc.uncompressed_size = uncomp_size;
                    desc.entry_count = shard_payload.len();
                    desc.merkle_hash = shard_payload.compute_merkle_hash()?;
                }
                // 未发生变更的分片：完全复用原有 blob_digest、compressed_size 与 merkle_hash (零开销)
            }

            // 3.4 合并 GC Roots 并重算全局 Merkle Root
            root_index.gc_roots.extend(new_roots);
            root_index.gc_roots.sort_unstable();
            root_index.gc_roots.dedup();
            root_index.recalculate_merkle_root()?;

            root_index.version = SCHEMA_VERSION_V8;
            root_index.generated = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            root_index.last_promoted_run =
                env::var("GITHUB_RUN_ID").ok().and_then(|v| v.parse().ok());

            // 3.5 推送架构专属 Sub-Manifest (如 cache-index-x86_64-linux)
            let arch_tag = format!("{}-{}", target_tag, sys.as_str());
            let descriptor = oci
                .indexes()
                .push_arch_manifest(&arch_tag, &root_index)
                .await?;

            info!(
                "Pushed Sharded Sub-Manifest for {}: digest {} (tag: {})",
                sys, descriptor.digest, arch_tag
            );

            Ok::<OciDescriptor, BuilderError>(descriptor)
        }
    });

    let manifest_descriptors: Vec<OciDescriptor> = try_join_all(push_futures).await?;

    // 4. 组装并原子发布顶层 OCI Image Index (cache-index)
    let final_descriptors = manifest_descriptors;
    oci.indexes()
        .update_single_writer(target_tag, |_existing| {
            let mut index = build_image_index(
                final_descriptors.clone(),
                "NixCache Multi-Architecture Global Index",
            );
            index.schema_version = 2;
            Ok(index)
        })
        .await?;

    info!(
        "Promote complete! Multi-Architecture OCI Image Index published for tag '{}'.",
        target_tag
    );

    let run_id = env::var("GITHUB_RUN_ID")
        .ok()
        .and_then(|v| v.parse::<u64>().ok());
    write_promote_step_summary(
        run_id,
        target_tag,
        total_promoted_entries,
        total_promoted_entries,
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use nixcache_core::{BuildReceipt, BuildStats, StoreHash, SystemArch};
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;

    #[test]
    fn test_promote_gc_roots_in_place_merge() {
        let root1 = StoreHash::parse("00000000000000000000000000000001").unwrap();
        let root2 = StoreHash::parse("00000000000000000000000000000002").unwrap();
        let root3 = StoreHash::parse("00000000000000000000000000000003").unwrap();

        let mut roots = vec![root3.clone(), root1.clone()];
        let incoming_roots = vec![root2.clone(), root1.clone()];
        roots.extend(incoming_roots);
        roots.sort_unstable();
        roots.dedup();

        assert_eq!(roots, vec![root1, root2, root3]);
    }

    #[tokio::test]
    async fn test_receipt_dir_parsing_in_promote() {
        let temp_dir = tempdir().unwrap();
        let receipts_dir = temp_dir.path().join("receipts");
        fs::create_dir_all(&receipts_dir).await.unwrap();

        let root1 = StoreHash::parse("00000000000000000000000000000001").unwrap();
        let root2 = StoreHash::parse("00000000000000000000000000000002").unwrap();

        let receipt1 = BuildReceipt::new(
            SystemArch::X86_64Linux,
            "test/repo".to_string(),
            "2026-08-28T00:00:00Z".to_string(),
            Some("key:pub".to_string()),
            HashMap::new(),
            vec![root1],
            BuildStats::default(),
            None,
        )
        .expect("test receipt should be constructible");

        let receipt2 = BuildReceipt::new(
            SystemArch::Aarch64Linux,
            "test/repo".to_string(),
            "2026-08-28T00:00:00Z".to_string(),
            Some("key:pub".to_string()),
            HashMap::new(),
            vec![root2],
            BuildStats::default(),
            None,
        )
        .expect("test receipt should be constructible");

        let r1_json = serde_json::to_string(&receipt1).unwrap();
        let r2_json = serde_json::to_string(&receipt2).unwrap();

        fs::write(receipts_dir.join("receipt-x86.json"), r1_json)
            .await
            .unwrap();
        fs::write(receipts_dir.join("receipt-arm.json"), r2_json)
            .await
            .unwrap();
        fs::write(receipts_dir.join("README.txt"), "some notes")
            .await
            .unwrap();

        let mut loaded = Vec::new();
        let mut dir_entries = fs::read_dir(&receipts_dir).await.unwrap();
        while let Some(entry) = dir_entries.next_entry().await.unwrap() {
            let p = entry.path();
            if p.is_file() && p.extension().and_then(|ext| ext.to_str()) == Some("json") {
                let content = fs::read_to_string(&p).await.unwrap();
                let receipt: BuildReceipt = serde_json::from_str(&content).unwrap();
                loaded.push(receipt);
            }
        }

        assert_eq!(loaded.len(), 2);
        let systems: HashSet<SystemArch> = loaded.into_iter().map(|r| r.system).collect();
        assert!(systems.contains(&SystemArch::X86_64Linux));
        assert!(systems.contains(&SystemArch::Aarch64Linux));
    }

    #[tokio::test]
    async fn test_collect_receipt_files_recursive() {
        let temp_dir = tempdir().unwrap();
        let base_dir = temp_dir.path().join("downloaded-receipts");
        let sub_dir1 = base_dir.join("nixcache-receipt-x86_64-linux");
        let sub_dir2 = base_dir.join("nixcache-receipt-aarch64-linux");
        fs::create_dir_all(&sub_dir1).await.unwrap();
        fs::create_dir_all(&sub_dir2).await.unwrap();

        let file1 = sub_dir1.join("receipt.json");
        let file2 = sub_dir2.join("receipt.json");
        let non_json = sub_dir1.join("log.txt");

        fs::write(&file1, "{}").await.unwrap();
        fs::write(&file2, "{}").await.unwrap();
        fs::write(&non_json, "log").await.unwrap();

        let files = collect_receipt_files(&[base_dir]).await.unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.contains(&file1));
        assert!(files.contains(&file2));
    }

    #[test]
    fn test_partial_shard_compaction_logic() {
        let h1 = StoreHash::parse("00000000000000000000000000000001").unwrap();
        let h2 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();

        let mut root =
            ShardedArchCacheIndexData::new(SystemArch::X86_64Linux, "test/repo", "ghcr.io");
        assert_eq!(root.shards.len(), NUM_SHARDS);
        let initial_root_hash = root.merkle_root.clone();

        // 模拟 shard 0 写入条目
        let sid1 = h1.shard_id() as usize;
        root.shards[sid1].entry_count = 1;
        root.shards[sid1].blob_digest =
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        root.shards[sid1].compressed_size = 1;
        root.shards[sid1].uncompressed_size = 1;
        root.shards[sid1].merkle_hash =
            "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string();
        root.recalculate_merkle_root().unwrap();

        let intermediate_root_hash = root.merkle_root.clone();
        assert_ne!(initial_root_hash, intermediate_root_hash);

        // 模拟 shard s6 写入条目，shard 0 保持不变（未被修改）
        let sid2 = h2.shard_id() as usize;
        let shard0_desc_before = root.shards[sid1].clone();

        root.shards[sid2].entry_count = 1;
        root.shards[sid2].blob_digest =
            "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        root.shards[sid2].compressed_size = 1;
        root.shards[sid2].uncompressed_size = 1;
        root.shards[sid2].merkle_hash =
            "sha256:2222222222222222222222222222222222222222222222222222222222222222".to_string();
        root.recalculate_merkle_root().unwrap();

        // shard 0 完全保持一致（零开销复用）
        assert_eq!(root.shards[sid1], shard0_desc_before);
        assert_ne!(intermediate_root_hash, root.merkle_root);
    }
}
