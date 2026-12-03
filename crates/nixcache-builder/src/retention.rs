// 最近上传策略：内容索引、独立账本和物理删除分别提交，失败后可幂等重试。
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    path::PathBuf,
    time::Instant,
};

use chrono::{Duration, Utc};
use futures_util::{StreamExt, stream};
use nixcache_core::{
    BuildReceipt, CoreError, IndexEntry, ShardDataPayload, ShardDescriptor,
    ShardedArchCacheIndexData, StoreHash, SystemArch, UploadLedger, partition_entries_by_shard,
};
use nixcache_oci::{
    NarReclaimStatus, OCI_IMAGE_MANIFEST_MEDIA_TYPE, OciArtifactManifest, OciClient, OciDescriptor,
    OciImageIndex, OciPlatform, OciTransport, RegistryCredentials, UPLOAD_LEDGER_ANNOTATION,
    build_image_index,
};
use nixcache_oci_backend::create_tokio_reqwest_client;
use serde_json::{from_slice, json};
use tokio::fs;
use tracing::info;

use crate::{
    cli::{GcArgs, GcReportFormat},
    error::BuilderError,
    gc_report::GcReport,
    progress::Progress,
    promote::collect_receipt_files,
};

// 小批并发元数据操作；不复制已有 NAR 字节，也不并发修改顶层索引。
const METADATA_CONCURRENCY: usize = 8;
const BASELINE_TAG: &str = "cache-index";

struct ArchSnapshot {
    root: ShardedArchCacheIndexData,
    descriptor: Option<OciDescriptor>,
    baseline: HashMap<StoreHash, IndexEntry>,
    entries: HashMap<StoreHash, IndexEntry>,
}

struct Snapshot {
    index: OciImageIndex,
    arches: BTreeMap<SystemArch, ArchSnapshot>,
}

impl Snapshot {
    async fn load<T: OciTransport + Clone>(
        oci: &OciClient<T>,
        tag: &str,
        progress: &Progress,
    ) -> Result<Self, BuilderError> {
        let index = match progress
            .wait("读取已发布的顶层索引", oci.manifests().fetch_artifact(tag))
            .await?
        {
            None => build_image_index(Vec::new(), "NixCache Multi-Architecture Global Index"),
            Some(artifact) => match artifact.manifest {
                OciArtifactManifest::Index(index) => index,
                _ => return Err(invalid("retention requires a multi-platform index")),
            },
        };
        let mut arches = BTreeMap::new();
        for descriptor in &index.manifests {
            let platform = descriptor
                .platform
                .as_ref()
                .ok_or_else(|| invalid("index descriptor has no platform"))?;
            let system = SystemArch::from_oci(
                &platform.os,
                &platform.architecture,
                platform.variant.as_deref(),
            );
            if !system.is_known() || arches.contains_key(&system) {
                return Err(invalid("unknown or duplicate index platform"));
            }
            // 从已提交的顶层摘要读取，不能把失败发布留下的可变架构 tag 当作基线。
            let root = progress
                .wait(
                    &format!("读取平台根索引 {system}"),
                    oci.indexes()
                        .get_sharded_root_by_descriptor(descriptor, &system),
                )
                .await?;
            let total = root.shards.iter().filter(|shard| !shard.is_empty()).count();
            let payloads =
                progress
                    .collect(
                        &format!("读取索引分片 {system}"),
                        total,
                        stream::iter(root.shards.iter().filter(|shard| !shard.is_empty()))
                            .map(|shard| async move {
                                oci.indexes().get_shard_data(shard, &system).await
                            })
                            .buffer_unordered(METADATA_CONCURRENCY),
                    )
                    .await?;
            let entries = payloads
                .into_iter()
                .flat_map(|payload| payload.entries)
                .collect::<HashMap<_, _>>();
            arches.insert(
                system,
                ArchSnapshot {
                    root,
                    descriptor: Some(descriptor.clone()),
                    baseline: entries.clone(),
                    entries,
                },
            );
        }
        Ok(Self { index, arches })
    }

    fn all_entries(&self) -> Vec<(StoreHash, IndexEntry)> {
        self.arches
            .values()
            .flat_map(|arch| {
                arch.entries
                    .iter()
                    .map(|(hash, entry)| (hash.clone(), entry.clone()))
            })
            .collect()
    }

    async fn publish<T: OciTransport + Clone>(
        &mut self,
        oci: &OciClient<T>,
        tag: &str,
        ledger: &mut UploadLedger,
        observed: Option<&HashSet<StoreHash>>,
        progress: &Progress,
    ) -> Result<(), BuilderError> {
        let mut descriptors = Vec::new();
        for (system, arch) in &mut self.arches {
            let desired = partition_entries_by_shard(arch.entries.clone());
            let old = partition_entries_by_shard(arch.baseline.clone());
            let changes = desired
                .keys()
                .chain(old.keys())
                .copied()
                .collect::<HashSet<_>>();
            let mut changed = arch.descriptor.is_none() || !arch.root.gc_roots.is_empty();
            let changes = changes
                .into_iter()
                .filter(|sid| desired.get(sid) != old.get(sid))
                .collect::<Vec<_>>();
            let updates = progress
                .collect(
                    &format!("写入索引分片 {system}"),
                    changes.len(),
                    stream::iter(changes)
                        .map(|sid| {
                            let entries = desired.get(&sid).cloned().unwrap_or_default();
                            async move {
                                let mut descriptor = ShardDescriptor::empty(sid)?;
                                if !entries.is_empty() {
                                    let payload = ShardDataPayload::with_entries(sid, entries)?;
                                    let (digest, compressed, uncompressed) =
                                        oci.indexes().push_shard_data(&payload).await?;
                                    descriptor.blob_digest = digest;
                                    descriptor.compressed_size = compressed;
                                    descriptor.uncompressed_size = uncompressed;
                                    descriptor.entry_count = payload.len();
                                    descriptor.merkle_hash = payload.compute_merkle_hash()?;
                                }
                                Ok::<_, BuilderError>(descriptor)
                            }
                        })
                        .buffer_unordered(METADATA_CONCURRENCY),
                )
                .await?;
            for descriptor in updates {
                changed = true;
                let shard_id = descriptor.shard_id as usize;
                arch.root.shards[shard_id] = descriptor;
            }
            if changed {
                // TTL 模式不保留永久根；连续 N 天未发布的最新配置同样可以到期。
                arch.root.gc_roots.clear();
                arch.root.recalculate_merkle_root()?;
                arch.root.generated = Utc::now().to_rfc3339();
                arch.root.last_promoted_run = env::var("GITHUB_RUN_ID")
                    .ok()
                    .and_then(|value| value.parse().ok());
                let digest = progress
                    .wait(
                        &format!("写入暂存平台索引 {system}"),
                        oci.indexes().push_sharded_root(
                            &format!("nixcache-staging-{tag}-{system}"),
                            &arch.root,
                        ),
                    )
                    .await?;
                arch.descriptor = Some(OciDescriptor {
                    media_type: OCI_IMAGE_MANIFEST_MEDIA_TYPE.into(),
                    digest,
                    size: 0,
                    platform: Some(OciPlatform::from_system(system)),
                    annotations: Some(HashMap::from([
                        ("org.nixos.nixcache.system".into(), system.to_string()),
                        (
                            "org.nixos.nixcache.merkle_root".into(),
                            arch.root.merkle_root.clone(),
                        ),
                    ])),
                });
            }
            descriptors.push(
                arch.descriptor
                    .clone()
                    .ok_or_else(|| invalid("missing architecture descriptor"))?,
            );
        }
        if let Some(observed) = observed {
            ledger.refresh_closure(&self.all_entries(), observed, Utc::now())?;
        }
        let ledger_digest = progress
            .wait("写入上传时间账本", oci.retention().write_ledger(ledger))
            .await?;
        let mut next = self.index.clone();
        next.manifests = descriptors;
        next.annotations
            .get_or_insert_default()
            .insert(UPLOAD_LEDGER_ANNOTATION.into(), ledger_digest);
        // 调用者必须串行化 promote/GC。此处一次写入使内容索引与账本指针一起生效。
        progress
            .wait("原子提交生产索引和账本指针", oci.indexes().put(tag, &next))
            .await?;
        self.index = next;
        // 兼容按架构 tag 读取的既有客户端：提交成功后才移动入口，全部同步后才允许回收 NAR。
        // 若中途失败，NAR 尚未删除；下次发布也会校正入口，即使内容分片没有变化。
        for (system, arch) in &self.arches {
            let descriptor = arch
                .descriptor
                .as_ref()
                .ok_or_else(|| invalid("missing committed architecture"))?;
            let arch_tag = format!("{tag}-{system}");
            progress
                .wait(&format!("同步平台读取入口 {system}"), async {
                    if oci.manifests().head(&arch_tag).await?.as_deref() != Some(&descriptor.digest)
                    {
                        let (json, _) = oci
                            .manifests()
                            .get_with_digest(&descriptor.digest)
                            .await?
                            .ok_or_else(|| invalid("committed architecture manifest is missing"))?;
                        oci.manifests().put(&arch_tag, &json).await?;
                    }
                    Ok::<_, BuilderError>(())
                })
                .await?;
        }
        for arch in self.arches.values_mut() {
            arch.baseline.clone_from(&arch.entries);
        }
        Ok(())
    }
}

pub async fn run_retained_promote(
    paths: &[PathBuf],
    repo: &str,
    registry: &str,
    tag: &str,
    credentials: impl Into<RegistryCredentials>,
) -> Result<(), BuilderError> {
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
    let started = Instant::now();
    let progress = Progress::stdout().with_transport(oci.transport().clone());
    let mut snapshot = Snapshot::load(&oci, tag, &progress).await?;
    let mut ledger = progress
        .wait(
            "读取上传时间账本",
            oci.retention().read_ledger(&snapshot.index),
        )
        .await?;
    let bootstrap = ledger.is_none();
    if bootstrap {
        progress.message("首次初始化上传时间账本，将为已有条目建立受控 NAR 清单");
    }
    let mut observed = HashSet::new();
    let mut incoming_nars = HashSet::new();
    let files = collect_receipt_files(paths).await;
    if files.is_empty() {
        return Err(invalid("tracked promotion requires receipts"));
    }
    let receipts_total = files.len();
    let receipts = progress
        .collect(
            "读取上传回执",
            receipts_total,
            stream::iter(files).then(|path| async {
                let receipt = from_slice(&fs::read(path).await?)?;
                Ok::<BuildReceipt, BuilderError>(receipt)
            }),
        )
        .await?;
    progress
        .wait("校验并合并上传回执", async {
            for receipt in receipts {
                receipt.validate_structure()?;
                if receipt.upload_complete != Some(true) {
                    return Err(invalid(
                        "receipt reports incomplete or unverified uploads; capture again",
                    ));
                }
                if oci.driver().canonicalize_repository(&receipt.repo) != oci.repo() {
                    return Err(invalid("receipt belongs to another repository"));
                }
                let seen = receipt.observed_paths.ok_or_else(|| {
                    invalid("receipt lacks observed_paths; recapture with current tools")
                })?;
                let seen = seen.into_iter().collect::<HashSet<_>>();
                if receipt.new_entries.keys().any(|hash| !seen.contains(hash)) {
                    return Err(invalid(
                        "receipt omitted an uploaded path from observed_paths",
                    ));
                }
                observed.extend(seen);
                let arch = snapshot
                    .arches
                    .entry(receipt.system)
                    .or_insert_with(|| ArchSnapshot {
                        root: ShardedArchCacheIndexData::new(
                            receipt.system,
                            oci.repo(),
                            oci.authority(),
                        ),
                        descriptor: None,
                        baseline: HashMap::new(),
                        entries: HashMap::new(),
                    });
                if let Some(key) = receipt.public_key.filter(|key| !key.is_empty()) {
                    if !arch.root.public_key.is_empty() && arch.root.public_key != key {
                        return Err(invalid("receipt public key conflicts with baseline"));
                    }
                    if arch.root.public_key != key {
                        arch.root.public_key = key;
                        arch.descriptor = None;
                    }
                }
                for entry in receipt.new_entries.values() {
                    incoming_nars.insert(entry.nar_digest.clone());
                }
                arch.entries.extend(receipt.new_entries);
            }
            Ok::<_, BuilderError>(())
        })
        .await?;
    let entries = snapshot.all_entries();
    let mut ledger = ledger.take().unwrap_or_else(|| {
        UploadLedger::new(oci.repo().into(), oci.authority().into(), Utc::now())
    });
    let mut sizes = BTreeMap::new();
    for (_, entry) in &entries {
        let size = entry
            .narinfo_meta
            .file_size
            .filter(|size| *size > 0)
            .ok_or_else(|| invalid("NAR compressed size is missing"))?;
        if sizes
            .insert(entry.nar_digest.clone(), size)
            .is_some_and(|previous| previous != size)
        {
            return Err(invalid("shared NAR has conflicting sizes"));
        }
    }
    ledger
        .retired_paths
        .retain(|digest, _| !sizes.contains_key(digest));
    let nar_total = sizes.len();
    let ensure = sizes
        .into_iter()
        .filter(|(digest, _)| !ledger.nars.contains_key(digest) || incoming_nars.contains(digest))
        .collect::<Vec<_>>();
    progress.message(&format!(
        "NAR 清单：共 {nar_total} 个，本轮需校验 {} 个",
        ensure.len()
    ));
    let anchors = progress
        .collect(
            "校验并准备 NAR 受控清单",
            ensure.len(),
            stream::iter(ensure)
                .map(|(digest, size)| {
                    let oci = &oci;
                    async move {
                        let artifact = oci.retention().ensure_nar(&digest, size, true).await?;
                        Ok::<_, BuilderError>((digest, artifact))
                    }
                })
                .buffer_unordered(METADATA_CONCURRENCY),
        )
        .await?;
    ledger.nars.extend(anchors);
    if bootstrap {
        // 旧缓存没有可靠的重复上传时间：首次接入时统一获得完整保留期。
        observed.extend(entries.iter().map(|(hash, _)| hash.clone()));
    }
    progress
        .wait("刷新上传时间及依赖闭包", async {
            ledger.refresh_closure(&entries, &observed, Utc::now())?;
            Ok::<_, BuilderError>(())
        })
        .await?;
    snapshot
        .publish(&oci, tag, &mut ledger, Some(&observed), &progress)
        .await?;
    progress.message(&format!(
        "发布完成：{} 个平台，{} 条索引记录，{} 条路径已确认续期，首次初始化={bootstrap}，总用时 {:.3} 秒",
        snapshot.arches.len(),
        entries.len(),
        observed.len(),
        started.elapsed().as_secs_f64()
    ));
    info!(
        bootstrap,
        observed_paths = observed.len(),
        "Upload ledger and content index committed"
    );
    Ok(())
}

pub async fn run_retained_gc(
    args: &GcArgs,
    repo: &str,
    registry: &str,
    credentials: impl Into<RegistryCredentials>,
) -> Result<(), BuilderError> {
    let started = Instant::now();
    let mut report = GcReport::new(args.report_format, args.report_file.as_deref())?;
    if args.report_format == GcReportFormat::Human {
        report.emit(json!({"event":"started", "retentionDays":args.resolve_retention_days(), "dryRun":args.dry_run}));
    }
    let result = retained_gc(args, repo, registry, credentials.into(), &mut report).await;
    if args.report_format == GcReportFormat::Human {
        Progress::gc_stdout().message(&format!(
            "回收{}：总用时 {:.3} 秒",
            if result.is_ok() { "结束" } else { "失败" },
            started.elapsed().as_secs_f64()
        ));
    }
    report.finish(result.is_ok());
    result
}

async fn retained_gc(
    args: &GcArgs,
    repo: &str,
    registry: &str,
    credentials: RegistryCredentials,
    output: &mut GcReport,
) -> Result<(), BuilderError> {
    let days = i64::try_from(args.resolve_retention_days())
        .map_err(|_| invalid("retention days overflow"))?;
    let duration = Duration::try_days(days)
        .filter(|_| days > 0)
        .ok_or_else(|| invalid("retention days must be positive"))?;
    let cutoff = Utc::now()
        .checked_sub_signed(duration)
        .ok_or_else(|| invalid("retention cutoff overflow"))?;
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
    let progress = if args.report_format == GcReportFormat::Human {
        Progress::gc_stdout().with_transport(oci.transport().clone())
    } else {
        Progress::default()
    };
    if args.check_permissions {
        if args.dry_run {
            return Err(invalid("check-permissions cannot be combined with dry-run"));
        }
        progress
            .wait(
                "检查包版本删除权限",
                oci.retention().check_delete_permission(),
            )
            .await?;
        info!("NAR package-version deletion permission verified using an empty probe");
        return Ok(());
    }
    if args.max_deletions == 0 {
        return Err(invalid("max-deletions must be positive"));
    }
    let mut snapshot = Snapshot::load(&oci, BASELINE_TAG, &progress).await?;
    let mut ledger = progress
        .wait(
            "读取上传时间账本",
            oci.retention().read_ledger(&snapshot.index),
        )
        .await?
        .ok_or_else(|| invalid("no committed upload ledger; run promote --track-uploads first"))?;
    let (entries, expired, live) = progress
        .wait("计算过期路径及存活引用", async {
            let entries = snapshot.all_entries();
            let expired =
                ledger.expired_hashes(&entries, args.resolve_retention_days(), Utc::now())?;
            for arch in snapshot.arches.values_mut() {
                arch.entries.retain(|hash, _| !expired.contains(hash));
            }
            ledger.uploads.retain(|hash, _| !expired.contains(hash));
            let live = snapshot
                .all_entries()
                .into_iter()
                .map(|(_, entry)| entry.nar_digest)
                .collect::<HashSet<_>>();
            Ok::<_, BuilderError>((entries, expired, live))
        })
        .await?;
    progress
        .wait(
            "扫描未登记的孤立 NAR",
            oci.retention()
                .discover_orphan_nars(&live, &mut ledger.nars, cutoff),
        )
        .await?;
    ledger
        .retired_paths
        .retain(|digest, _| !live.contains(digest) && ledger.nars.contains_key(digest));
    let mut expired_paths = BTreeMap::new();
    for (hash, entry) in &entries {
        if !expired.contains(hash) {
            continue;
        }
        let shared = live.contains(&entry.nar_digest);
        if !shared && ledger.nars.contains_key(&entry.nar_digest) {
            ledger
                .retired_paths
                .entry(entry.nar_digest.clone())
                .or_default()
                .insert(entry.narinfo_meta.store_path.clone());
        }
        let stored = ledger
            .nars
            .get(&entry.nar_digest)
            .map(|artifact| artifact.compressed_size)
            .or(entry.narinfo_meta.file_size.filter(|size| *size > 0));
        expired_paths.insert(hash.clone(), json!({"storePath":entry.narinfo_meta.store_path, "narDigest":entry.nar_digest, "storedBytes":stored, "shared":shared}));
    }
    let candidates = ledger
        .nars
        .iter()
        .filter(|(digest, _)| !live.contains(*digest))
        .map(|(digest, artifact)| (digest.clone(), artifact.clone()))
        .collect::<BTreeMap<_, _>>();
    let candidate_rows = candidates.iter().map(|(digest, artifact)| json!({"narDigest":digest,"manifestDigest":artifact.manifest_digest,"storedBytes":artifact.compressed_size,"storePaths":ledger.retired_paths.get(digest).cloned().unwrap_or_default()})).collect::<Vec<_>>();
    output.emit(json!({"policy":"last-uploaded", "retentionDays":days, "expiredEntries":expired.len(), "expiredPaths":expired_paths.into_values().collect::<Vec<_>>(), "candidateNarVersions":candidates.len(), "candidateNars":candidate_rows, "eligibleCompressedBytes":candidates.values().map(|artifact|artifact.compressed_size).sum::<u64>(), "maxDeletions":args.max_deletions,"dryRun":args.dry_run}));
    if args.dry_run {
        return Ok(());
    }
    if !candidates.is_empty() {
        progress
            .wait(
                "检查包版本删除权限",
                oci.retention().check_delete_permission(),
            )
            .await?;
    } else {
        progress.message("无候选 NAR，跳过删除权限探测和版本删除");
    }
    ledger.updated = Utc::now().to_rfc3339();
    // 先提交逻辑移除和待删除路径关联；删除失败时，下轮仍能恢复路径明细。
    snapshot
        .publish(&oci, BASELINE_TAG, &mut ledger, None, &progress)
        .await?;
    output.emit(json!({"event":"indexCommitted","expiredEntries":expired.len()}));
    let report = progress.wait("删除 NAR 版本并确认结果", oci.retention().reclaim_nars_with_observer(&ledger.nars, &live, args.max_deletions, |digest, status| {
        if let Some(artifact) = candidates.get(digest) {
            let status = match status { NarReclaimStatus::Deleted=>"deleted", NarReclaimStatus::AlreadyAbsent=>"already-absent" };
            output.emit(json!({"event":"narResult","status":status,"narDigest":digest,"manifestDigest":artifact.manifest_digest,"storedBytes":artifact.compressed_size,"storePaths":ledger.retired_paths.get(digest).cloned().unwrap_or_default()}));
        }
    })).await?;
    let deleted_size = report
        .deleted
        .iter()
        .filter_map(|digest| candidates.get(digest))
        .map(|artifact| artifact.compressed_size)
        .sum::<u64>();
    if !report.removed.is_empty() {
        ledger
            .nars
            .retain(|digest, _| !report.removed.contains(digest));
        ledger
            .retired_paths
            .retain(|digest, _| !report.removed.contains(digest));
        ledger.updated = Utc::now().to_rfc3339();
        snapshot
            .publish(&oci, BASELINE_TAG, &mut ledger, None, &progress)
            .await?;
    }
    output.emit(json!({"deletedNarVersions":report.deleted.len(),"alreadyAbsentNarVersions":report.already_absent.len(),"confirmedAbsentNarVersions":report.removed.len(),"deletedStoredBytes":deleted_size,"pendingNarVersions":report.remaining,"physicalSpaceReclamation":"registry-controlled"}));
    Ok(())
}

fn invalid(details: &str) -> BuilderError {
    CoreError::InvalidIndex {
        details: details.into(),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nixcache_core::BuildStats;
    use serde_json::to_vec;
    use tempfile::tempdir;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    use super::*;

    #[tokio::test]
    async fn incomplete_receipt_never_commits_content_or_freshness() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let directory = tempdir().unwrap();
        let path = directory.path().join("receipt.json");
        let mut receipt = BuildReceipt::new(
            SystemArch::X86_64Linux,
            "test/cache".into(),
            Utc::now().to_rfc3339(),
            None,
            HashMap::new(),
            vec![],
            BuildStats::default(),
            None,
        )
        .unwrap();
        receipt.observed_paths = Some(vec![]);
        receipt.upload_complete = Some(false);
        fs::write(&path, to_vec(&receipt).unwrap()).await.unwrap();
        let error = run_retained_promote(&[path], "test/cache", &server.uri(), "cache-index", "")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("incomplete"));
        assert!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|request| request.method.as_str() == "GET")
        );
    }

    fn empty_snapshot() -> Snapshot {
        let system = SystemArch::X86_64Linux;
        Snapshot {
            index: build_image_index(vec![], "test"),
            arches: BTreeMap::from([(
                system,
                ArchSnapshot {
                    root: ShardedArchCacheIndexData::new(system, "test/cache", "example.com"),
                    descriptor: None,
                    baseline: HashMap::new(),
                    entries: HashMap::new(),
                },
            )]),
        }
    }

    #[tokio::test]
    async fn failed_global_commit_does_not_move_a_client_architecture_tag() {
        use bytes::Bytes;
        use nixcache_oci::{MockResponse, MockRouterTransport};
        use reqwest::{StatusCode, header::HeaderMap};
        let transport = MockRouterTransport::default();
        transport.add_route(
            "PUT",
            "/manifests/cache-index",
            MockResponse {
                status: StatusCode::BAD_REQUEST,
                headers: HeaderMap::new(),
                body: Bytes::new(),
            },
        );
        let oci = OciClient::with_transport(
            "example.com",
            "test/cache",
            "",
            true,
            transport,
            Default::default(),
        )
        .unwrap();
        let mut snapshot = empty_snapshot();
        let mut ledger = UploadLedger::new("test/cache".into(), "example.com".into(), Utc::now());
        assert!(
            snapshot
                .publish(&oci, "cache-index", &mut ledger, None, &Progress::default())
                .await
                .is_err()
        );
        assert!(
            oci.manifests()
                .head("cache-index-x86_64-linux")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            oci.manifests()
                .head("nixcache-staging-cache-index-x86_64-linux")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn pure_refresh_reuses_architecture_and_content_shards() {
        use nixcache_oci::MockRouterTransport;
        let transport = MockRouterTransport::default();
        let oci = OciClient::with_transport(
            "example.com",
            "test/cache",
            "",
            true,
            transport.clone(),
            Default::default(),
        )
        .unwrap();
        let mut snapshot = empty_snapshot();
        let mut ledger = UploadLedger::new("test/cache".into(), "example.com".into(), Utc::now());
        snapshot
            .publish(&oci, "cache-index", &mut ledger, None, &Progress::default())
            .await
            .unwrap();
        let original = snapshot.index.manifests.clone();
        while transport.put_requests.pop().is_some() {}
        snapshot
            .publish(
                &oci,
                "cache-index",
                &mut ledger,
                Some(&HashSet::new()),
                &Progress::default(),
            )
            .await
            .unwrap();
        assert_eq!(snapshot.index.manifests, original);
        while let Some(request) = transport.put_requests.pop() {
            assert!(!request.url.contains("/manifests/nixcache-staging-"));
            assert!(!request.url.ends_with("/manifests/cache-index-x86_64-linux"));
        }
    }
}
