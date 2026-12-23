//! 最近上传策略。先提交逻辑移除，删除受控版本，再记录检查点。
use std::{
    collections::{BTreeMap, HashSet},
    env,
    time::Instant,
};

use nixcache_core::{CoreError, retention::retention_cutoff, timestamp::precise_offset};
use nixcache_ghcr::{
    NarReclaimStatus, OciClient, OciTransport, RegistryCredentials, Visibility,
    create_tokio_reqwest_client,
};
use serde_json::json;
use time::UtcDateTime;

use crate::{
    cli::{GcArgs, GcReportFormat},
    error::BuilderError,
    gc_report::GcReport,
    options::DEFAULT_BASELINE_TAG as BASELINE_TAG,
    progress::Progress,
    snapshot::Snapshot,
};

pub(crate) fn private_required() -> Result<bool, BuilderError> {
    match env::var("NIXCACHE_REQUIRE_PRIVATE") {
        Err(env::VarError::NotPresent) => Ok(false),
        Ok(ref v) if v == "true" => Ok(true),
        Ok(ref v) if v == "false" => Ok(false),
        _ => Err(invalid("NIXCACHE_REQUIRE_PRIVATE must be true or false")),
    }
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
    let visibility = oci.github()?.visibility().await?.ok_or_else(|| {
        invalid("无法确认缓存包存在，请检查访问权限。新缓存请先运行 nixcache init")
    })?;
    if private_required()? && visibility != Visibility::Private {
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
    check_existing_package(&oci).await?;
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
    let original = ledger.clone();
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
    // 两种候选共享同一次枚举。实际删除前和删除后仍重新读取版本，防止误删。
    let versions = progress
        .wait("枚举缓存包版本", oci.github()?.list_package_versions())
        .await?;
    progress
        .wait(
            "扫描未登记的孤立 NAR",
            oci.retention()
                .discover_orphan_nars(&live, &mut ledger.nars, cutoff, &versions),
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
    // 历史快照始终保留 72 小时，独立于调用方选择的路径保留天数。
    let history_cutoff = retention_cutoff(now, 3)?;
    let history = progress
        .wait(
            "确认过期历史快照",
            oci.indexes().plan_history(
                &snapshot.digest,
                &versions,
                history_cutoff,
                args.max_deletions,
            ),
        )
        .await?;
    let nar_limit = nar_budget(args.max_deletions, history.len());
    let candidate_rows = candidates.iter().map(|(digest, artifact)| json!({"narDigest":digest,"manifestDigest":artifact.manifest_digest,"storedBytes":artifact.compressed_size,"storePaths":ledger.retired_paths.get(digest).cloned().unwrap_or_default()})).collect::<Vec<_>>();
    output.emit(json!({"policy":"last-uploaded", "retentionDays":days, "expiredEntries":expired.len(), "expiredPaths":expired_paths.into_values().collect::<Vec<_>>(), "plannedHistoryVersions":history.len(),"candidateNarVersions":candidates.len(), "candidateNars":candidate_rows, "eligibleCompressedBytes":candidates.values().map(|artifact|artifact.compressed_size).sum::<u64>(), "maxDeletions":args.max_deletions,"dryRun":args.dry_run}));
    if args.dry_run {
        return Ok(());
    }
    check_existing_package(&oci).await?;
    if !candidates.is_empty() || !history.is_empty() {
        progress
            .wait(
                "检查包版本删除权限",
                oci.retention().check_delete_permission(),
            )
            .await?;
    } else {
        progress.message("无候选版本，跳过删除权限探测和版本删除");
    }
    if !expired.is_empty() || ledger != original {
        ledger.updated = precise_offset(UtcDateTime::now());
        // 先提交逻辑移除和待删除路径关联；删除失败时，下轮仍能恢复路径明细。
        snapshot
            .publish(&oci, BASELINE_TAG, &mut ledger, None, &progress)
            .await?;
        output.emit(json!({"event":"indexCommitted","expiredEntries":expired.len()}));
    } else {
        output.emit(json!({"event":"indexUnchanged"}));
    }
    let report = progress.wait("删除 NAR 版本并确认结果", oci.retention().reclaim_nars_with_observer(&ledger.nars, &live, nar_limit, |digest, status| {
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
    let history_deleted = progress
        .wait(
            "删除历史快照",
            oci.indexes()
                .reclaim_history(&history, args.max_deletions - report.removed.len()),
        )
        .await?;
    output.emit(json!({"deletedHistoryVersions":history_deleted, "deletedNarVersions":report.deleted.len(),"alreadyAbsentNarVersions":report.already_absent.len(),"confirmedAbsentNarVersions":report.removed.len(),"deletedStoredBytes":deleted_size,"pendingNarVersions":report.remaining,"physicalSpaceReclamation":"registry-controlled"}));
    Ok(())
}

// 生产上限 1000 时历史快照预留 100 个，未用额度归还 NAR。小于十个时优先 NAR。
fn nar_budget(limit: usize, history: usize) -> usize {
    limit - (limit / 10).min(history)
}

#[test]
fn both_version_classes_can_borrow_unused_capacity() {
    for (limit, history, nars, expected) in [
        (1000, 2000, 2000, (900, 100)),
        (1000, 20, 1800, (980, 20)),
        (1000, 1200, 80, (80, 920)),
        (1, 10, 10, (1, 0)),
        (1, 10, 0, (0, 1)),
    ] {
        let n = nar_budget(limit, history).min(nars);
        assert_eq!((n, history.min(limit - n)), expected);
    }
}

pub(crate) fn invalid(details: &str) -> BuilderError {
    CoreError::InvalidIndex {
        details: details.into(),
    }
    .into()
}
