// 最近上传策略：内容索引、独立账本和物理删除分别提交，失败后可幂等重试。
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    path::PathBuf,
    time::{Duration, Instant},
};

use futures_util::{StreamExt, stream};
use nixcache_core::{
    CacheIndexRoot, CoreError, IndexEntry, ShardDataPayload, ShardDescriptor, StoreHash,
    UploadLedger, partition_entries_by_shard, retention::retention_cutoff,
    timestamp::precise_offset,
};
use nixcache_ghcr::{
    NarReclaimStatus, OciClient, OciImageManifest, OciTransport, RegistryCredentials,
    UPLOAD_LEDGER_TAG, create_tokio_reqwest_client,
};
use serde_json::json;
use time::UtcDateTime;
use tokio::time::sleep;
use tracing::info;

use crate::{
    cli::{GcArgs, GcReportFormat},
    error::BuilderError,
    gc_report::GcReport,
    options::DEFAULT_BASELINE_TAG as BASELINE_TAG,
    progress::Progress,
    receipt::read_all,
};

// 小批并发元数据操作；不复制已有 NAR 字节，也不并发修改顶层索引。
const METADATA_CONCURRENCY: usize = 8;

pub(crate) struct Snapshot {
    index: OciImageManifest,
    pub(crate) root: CacheIndexRoot,
    pub(crate) entries: HashMap<StoreHash, IndexEntry>,
}

const MARKER: &str = "nixcache-empty-v9";
// GHCR 新建的包及版本可能稍后才在 Packages API 可见。立即查询一次，再指数退避。
const VISIBILITY_DELAYS_SECS: [u64; 4] = [0, 1, 2, 4];

pub async fn prepare_private(
    registry: &str,
    repo: &str,
    credentials: RegistryCredentials,
) -> Result<(), BuilderError> {
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
    ensure_cache(&oci, true).await?;
    Ok(())
}

pub(crate) fn private_required() -> Result<bool, BuilderError> {
    match env::var("NIXCACHE_REQUIRE_PRIVATE") {
        Err(env::VarError::NotPresent) => Ok(false),
        Ok(ref v) if v == "true" => Ok(true),
        Ok(ref v) if v == "false" => Ok(false),
        _ => Err(invalid("NIXCACHE_REQUIRE_PRIVATE must be true or false")),
    }
}

async fn check_visibility<T: OciTransport + Clone>(oci: &OciClient<T>) -> Result<(), BuilderError> {
    if private_required()? && oci.github()?.visibility().await?.as_deref() != Some("private") {
        return Err(invalid("cannot confirm private package"));
    }
    Ok(())
}

/// 只有构建流程能建立空缓存。旧数据、意外版本及不明确的权限都不能触发重置。
pub(crate) async fn ensure_cache<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    private: bool,
) -> Result<CacheIndexRoot, BuilderError> {
    let indexes = oci.indexes();
    let manifests = oci.manifests();
    let api = oci.github()?;
    let exists = manifests.head(BASELINE_TAG).await?.is_some();
    let mut visibility = api.visibility().await?;
    if visibility.is_none() && !exists {
        // 空清单不含用户内容，只在缺少包时写入，避免私有数据早于权限检查。
        if manifests.head(MARKER).await?.is_none() {
            indexes.write_initial_marker(MARKER).await?;
        }
        for delay in VISIBILITY_DELAYS_SECS {
            sleep(Duration::from_secs(delay)).await;
            visibility = api.visibility().await?;
            if visibility.is_some() {
                break;
            }
        }
    }
    if visibility.is_none() || (private && visibility.as_deref() != Some("private")) {
        return Err(invalid("cannot confirm expected GHCR package visibility"));
    }
    if let Some((manifest, _)) = indexes.get_image_manifest(BASELINE_TAG).await? {
        let root = indexes
            .decode_root_manifest(&manifest, BASELINE_TAG)
            .await?;
        oci.retention()
            .read_ledger(&manifest)
            .await?
            .ok_or_else(|| invalid("missing upload ledger"))?;
        return Ok(root);
    }
    if exists {
        return Err(invalid("production index disappeared"));
    }
    // 保留中断后已经上传的空账本。通过清单摘要核实所有历史版本，禁止混用旧包。
    let mut marker = indexes.get_image_manifest(MARKER).await?;
    if marker.is_none() {
        if api
            .version_page(1)
            .await?
            .is_none_or(|rows| !rows.is_empty())
        {
            return Err(invalid("existing versions without a global index"));
        }
        indexes.write_initial_marker(MARKER).await?;
        marker = indexes.get_image_manifest(MARKER).await?;
    }
    let (marker, marker_digest) = marker.ok_or_else(|| invalid("missing initialization marker"))?;
    if !indexes.is_initial_marker(&marker) {
        return Err(invalid("unexpected initialization marker"));
    }
    let staged = indexes.get_image_manifest(UPLOAD_LEDGER_TAG).await?;
    let mut allowed = HashSet::from([marker_digest]);
    if let Some((_, digest)) = &staged {
        allowed.insert(digest.clone());
    }
    let mut verified = false;
    for delay in VISIBILITY_DELAYS_SECS {
        sleep(Duration::from_secs(delay)).await;
        let versions = api
            .version_page(1)
            .await?
            .ok_or_else(|| invalid("cannot verify empty package"))?;
        if versions.iter().any(|v| !allowed.contains(&v.name)) {
            return Err(invalid("package is not empty"));
        }
        if versions
            .into_iter()
            .map(|row| row.name)
            .collect::<HashSet<_>>()
            == allowed
        {
            verified = true;
            break;
        }
    }
    if !verified {
        return Err(invalid("initialization versions are incomplete"));
    }
    let ledger_digest = if let Some((_, digest)) = staged {
        let ledger = oci.retention().read_ledger_digest(&digest).await?;
        if !ledger.nars.is_empty() || !ledger.uploads.is_empty() || !ledger.retired_paths.is_empty()
        {
            return Err(invalid("refusing to reset existing ledger"));
        }
        digest
    } else {
        oci.retention()
            .write_ledger(&UploadLedger::new(
                oci.repo().into(),
                oci.authority().into(),
                UtcDateTime::now(),
            ))
            .await?
    };
    if manifests.head(BASELINE_TAG).await?.is_some() {
        return Err(invalid("concurrent initialization"));
    }
    let root = CacheIndexRoot::new(oci.repo(), oci.authority());
    indexes.commit(BASELINE_TAG, &root, &ledger_digest).await?;
    Ok(root)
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
        let (index, _) = progress
            .wait("读取全局生产索引", oci.indexes().get_image_manifest(tag))
            .await?
            .ok_or_else(|| invalid("missing global cache index"))?;
        let root = oci.indexes().decode_root_manifest(&index, tag).await?;
        let entries = load_entries(oci, &root, progress).await?;
        Ok(Self {
            root,
            index,
            entries,
        })
    }

    fn all_entries(&self) -> Vec<(StoreHash, IndexEntry)> {
        self.entries
            .iter()
            .map(|(h, e)| (h.clone(), e.clone()))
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
        progress
            .wait(
                "提交全局索引和账本",
                oci.indexes().commit(tag, &self.root, &digest),
            )
            .await?;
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
    check_visibility(&oci).await?;
    let started = Instant::now();
    let progress = Progress::stdout().with_transport(oci.transport().clone());
    let mut snapshot = Snapshot::load(&oci, tag, &progress).await?;
    let mut ledger = progress
        .wait(
            "读取上传时间账本",
            oci.retention().read_ledger(&snapshot.index),
        )
        .await?;
    let mut ledger = ledger
        .take()
        .ok_or_else(|| invalid("missing committed ledger"))?;
    let mut observed = HashSet::new();
    let mut incoming_nars = HashSet::new();
    let receipts = read_all(paths, &oci, &snapshot).await?;
    let platforms = receipts.len();
    for receipt in receipts {
        observed.extend(receipt.observed_paths.into_iter().flatten());
        snapshot.root.public_key = receipt
            .public_key
            .ok_or_else(|| invalid("missing receipt key"))?;
        for (hash, entry) in receipt.new_entries {
            // 先前的条目或第一份回执确定压缩归档。原始内容已跨全部回执核对。
            let chosen = snapshot.entries.entry(hash).or_insert(entry);
            incoming_nars.insert(chosen.nar_digest.clone());
        }
    }
    let entries = snapshot.all_entries();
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
    snapshot
        .publish(&oci, tag, &mut ledger, Some(&observed), &progress)
        .await?;
    progress.message(&format!(
        "发布完成：{} 个平台，{} 条索引记录，{} 条路径已确认续期，总用时 {:.3} 秒",
        platforms,
        entries.len(),
        observed.len(),
        started.elapsed().as_secs_f64()
    ));
    info!(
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

pub async fn check_existing_package<T: OciTransport + Clone>(
    oci: &OciClient<T>,
) -> Result<(), BuilderError> {
    let visibility = oci
        .github()?
        .visibility()
        .await?
        .ok_or_else(|| invalid("cannot confirm existing package"))?;
    if private_required()? && visibility != "private" {
        return Err(invalid("cannot confirm private package"));
    }
    Ok(())
}

async fn retained_gc(
    args: &GcArgs,
    repo: &str,
    registry: &str,
    credentials: RegistryCredentials,
    output: &mut GcReport,
) -> Result<(), BuilderError> {
    let now = UtcDateTime::now();
    let days = args.resolve_retention_days();
    let cutoff = retention_cutoff(now, days)?;
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
    check_visibility(&oci).await?;
    let progress = if args.report_format == GcReportFormat::Human {
        Progress::gc_stdout().with_transport(oci.transport().clone())
    } else {
        Progress::default()
    };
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
        .ok_or_else(|| invalid("no committed upload ledger"))?;
    let (entries, expired, live) = progress
        .wait("计算过期路径及存活引用", async {
            let entries = snapshot.all_entries();
            let expired = ledger.expired_hashes(&entries, days, now)?;
            snapshot.entries.retain(|hash, _| !expired.contains(hash));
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
    ledger.updated = precise_offset(UtcDateTime::now());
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
        ledger.updated = precise_offset(UtcDateTime::now());
        snapshot
            .publish(&oci, BASELINE_TAG, &mut ledger, None, &progress)
            .await?;
    }
    output.emit(json!({"deletedNarVersions":report.deleted.len(),"alreadyAbsentNarVersions":report.already_absent.len(),"confirmedAbsentNarVersions":report.removed.len(),"deletedStoredBytes":deleted_size,"pendingNarVersions":report.remaining,"physicalSpaceReclamation":"registry-controlled"}));
    Ok(())
}

pub(crate) fn invalid(details: &str) -> BuilderError {
    CoreError::InvalidIndex {
        details: details.into(),
    }
    .into()
}
