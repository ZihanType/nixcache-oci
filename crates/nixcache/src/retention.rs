//! 最近上传策略。先提交逻辑移除，删除受控版本，再记录检查点。
use std::{
    collections::{BTreeMap, HashSet},
    env,
    time::Instant,
};

use nixcache_core::{
    CoreError, NarArtifact, NarDigest,
    gc::{Archive, ExpiredPage, GcCommit, GcOperation, RETENTION_DAYS, VERSION_BATCH, Version},
    retention::retention_cutoff,
};
use nixcache_ghcr::{NarReclaimStatus, RegistryCredentials, create_tokio_reqwest_client};
use serde_json::{Value, from_str, json};
use time::UtcDateTime;

use crate::{
    cli::{GcArgs, GcReportFormat},
    error::BuilderError,
    gc_report::GcReport,
    init::check_private_package,
    metadata::MaintenanceClient,
    progress::Progress,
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
    // D1 的旧归档清单不能依据日常回收计划删除。须在任何元数据写入和权限探测前拒绝。
    if !args.dry_run {
        return Err(invalid("旧格式清单只读，禁止执行旧版回收"));
    }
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
    if args.max_deletions == 0 || args.resolve_retention_days() != RETENTION_DAYS {
        return Err(invalid("回收上限必须为正，保留期固定为三天"));
    }
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
    check_private_package(&oci).await?;
    let metadata = MaintenanceClient::new(repo)?;
    let progress = if args.report_format == GcReportFormat::Human {
        Progress::gc_stdout().with_transport(oci.transport().clone())
    } else {
        Progress::default()
    };
    let mut plan = progress
        .wait("计算过期路径及存活引用", plan(&metadata))
        .await?;
    let at = UtcDateTime::from_unix_timestamp(plan.at).map_err(|_| invalid("回收时间异常"))?;
    let cutoff = retention_cutoff(at, RETENTION_DAYS)?;
    let package_versions = progress
        .wait("枚举缓存包版本", oci.github()?.list_package_versions())
        .await?;
    progress
        .wait(
            "扫描未登记的孤立 NAR",
            oci.retention().discover_orphan_nars(
                &plan.live,
                &mut plan.candidates,
                cutoff,
                &package_versions,
            ),
        )
        .await?;
    let candidates = &plan.candidates;
    let details = candidates
        .iter()
        .map(|(digest, artifact)| {
            json!({
                "narDigest":digest, "manifestDigest":artifact.manifest_digest,
                "storedBytes":artifact.compressed_size, "storePaths":plan.retired.get(digest)
            })
        })
        .collect::<Vec<_>>();
    output.emit(
        json!({"policy":"last-uploaded", "retentionDays":RETENTION_DAYS,
        "expiredEntries":plan.expired.len(), "expiredPaths":plan.expired,
        "candidateNarVersions":candidates.len(), "candidateNars":details,
        "eligibleCompressedBytes":candidates.values().map(|a|a.compressed_size).sum::<u64>(),
        "maxDeletions":args.max_deletions, "dryRun":args.dry_run}),
    );
    if args.dry_run {
        return Ok(());
    }
    check_private_package(&oci).await?;
    if !candidates.is_empty() {
        progress
            .wait(
                "检查包版本删除权限",
                oci.retention().check_delete_permission(),
            )
            .await?;
    }
    let orphans = candidates
        .iter()
        .filter(|(digest, _)| !plan.retired.contains_key(*digest))
        .map(|(d, a)| (d.clone(), a.clone()))
        .collect::<BTreeMap<_, _>>();
    for batch in versions(&orphans)?.chunks(VERSION_BATCH) {
        metadata
            .gc::<()>(GcOperation::QueueOrphans(batch.to_vec()))
            .await?;
    }
    // 即使没有路径过期，也要封存已超时的轮次并清理历史操作明细。
    let GcCommit { removed, cleanup } = metadata.gc(GcOperation::Commit { at: plan.at }).await?;
    output.emit(json!({"event":"operationCleanup","cost":cleanup}));
    if removed != plan.expired.len() {
        return Err(invalid("回收期间生产索引发生变化，请重新核对"));
    }
    if removed > 0 {
        output.emit(json!({"event":"indexCommitted","expiredEntries":removed}));
    } else {
        output.emit(json!({"event":"indexUnchanged"}));
    }
    // 整轮外部互斥。提交后复核本批清单身份和全局存活引用，任一不符即停止。
    let mut confirmed = candidates
        .iter()
        .take(args.max_deletions)
        .map(|(d, a)| (d.clone(), a.clone()))
        .collect::<BTreeMap<_, _>>();
    for batch in versions(&confirmed)?.chunks(VERSION_BATCH) {
        let eligible: HashSet<NarDigest> =
            metadata.gc(GcOperation::Confirm(batch.to_vec())).await?;
        if eligible.len() != batch.len() || batch.iter().any(|v| !eligible.contains(&v.digest)) {
            return Err(invalid("待回收归档身份或引用发生变化，请重新核对"));
        }
    }
    let result = progress
        .wait(
            "删除 NAR 版本并确认结果",
            oci.retention().reclaim_nars_with_observer(
                &confirmed,
                &plan.live,
                args.max_deletions,
                |digest, status| {
                    let artifact = &confirmed[digest];
                    let status = match status {
                        NarReclaimStatus::Deleted => "deleted",
                        NarReclaimStatus::AlreadyAbsent => "already-absent",
                    };
                    output.emit(json!({
                        "event":"narResult", "status":status, "narDigest":digest,
                        "manifestDigest":artifact.manifest_digest, "storedBytes":artifact.compressed_size,
                        "storePaths":plan.retired.get(digest)
                    }));
                },
            ),
        )
        .await?;
    let deleted_size = result
        .deleted
        .iter()
        .map(|digest| confirmed[digest].compressed_size)
        .sum::<u64>();
    // observer 只是进度。只有在 Packages 列表复核成功后才从 D1 撤销待回收记录。
    confirmed.retain(|digest, _| result.removed.contains(digest));
    for batch in versions(&confirmed)?.chunks(VERSION_BATCH) {
        let recorded: HashSet<NarDigest> = metadata.gc(GcOperation::Record(batch.to_vec())).await?;
        if batch.iter().any(|v| !recorded.contains(&v.digest)) {
            return Err(invalid("待回收归档登记失败"));
        }
    }
    output.emit(json!({
        "deletedNarVersions":result.deleted.len(), "alreadyAbsentNarVersions":result.already_absent.len(),
        "confirmedAbsentNarVersions":result.removed.len(), "deletedStoredBytes":deleted_size,
        "pendingNarVersions":candidates.len() - result.removed.len(), "physicalSpaceReclamation":"registry-controlled"
    }));
    Ok(())
}

fn versions(archives: &BTreeMap<NarDigest, NarArtifact>) -> Result<Vec<Version>, BuilderError> {
    archives
        .iter()
        .map(|(digest, artifact)| {
            Ok(Version {
                digest: digest.clone(),
                manifest_digest: NarDigest::parse(&artifact.manifest_digest)?,
                compressed_size: artifact.compressed_size,
            })
        })
        .collect()
}

struct Plan {
    at: i64,
    expired: Vec<Value>,
    live: HashSet<NarDigest>,
    candidates: BTreeMap<NarDigest, NarArtifact>,
    retired: BTreeMap<NarDigest, Vec<String>>,
}

async fn plan(metadata: &MaintenanceClient) -> Result<Plan, BuilderError> {
    let mut paths: BTreeMap<NarDigest, Vec<String>> = BTreeMap::new();
    let mut cursor = None;
    let mut at = None;
    let time = loop {
        let page: ExpiredPage = metadata
            .gc(GcOperation::Expired {
                at,
                after: cursor.clone(),
            })
            .await?;
        if at.is_some_and(|t| t != page.at) {
            return Err(invalid("回收截止时间不一致"));
        }
        at = Some(page.at);
        if page.paths.is_empty() {
            break page.at;
        }
        for row in page.paths {
            if cursor.as_ref().is_some_and(|prev| prev >= &row.store_hash) {
                return Err(invalid("待回收路径顺序异常"));
            }
            cursor = Some(row.store_hash);
            paths.entry(row.digest).or_default().push(row.path);
        }
    };
    let mut plan = Plan {
        at: time,
        expired: Vec::new(),
        live: HashSet::new(),
        candidates: BTreeMap::new(),
        retired: BTreeMap::new(),
    };
    let mut after = None;
    loop {
        let page: Vec<Archive> = metadata
            .gc(GcOperation::Inventory {
                at: time,
                after: after.clone(),
            })
            .await?;
        if page.is_empty() {
            break;
        }
        for row in page {
            let digest = row.digest;
            if after.as_ref().is_some_and(|prev| prev >= &digest) || row.compressed_size == 0 {
                return Err(invalid("待回收归档描述异常"));
            }
            after = Some(digest.clone());
            let removed = paths.remove(&digest).unwrap_or_default();
            if row.ref_count < removed.len() {
                return Err(invalid("归档引用数异常"));
            }
            let shared = row.ref_count > removed.len() || row.waiting != 0;
            for path in &removed {
                plan.expired
                    .push(json!({"storePath":path, "narDigest":digest,
                    "storedBytes":row.compressed_size, "shared":shared}));
            }
            if shared {
                plan.live.insert(digest);
            } else {
                let mut retired: Vec<String> = from_str(row.retired.as_deref().unwrap_or("[]"))?;
                retired.extend(removed);
                plan.retired.insert(digest.clone(), retired);
                plan.candidates.insert(
                    digest,
                    NarArtifact {
                        manifest_digest: row.manifest_digest.into_inner(),
                        compressed_size: row.compressed_size,
                    },
                );
            }
        }
    }
    if !paths.is_empty() {
        return Err(invalid("待回收路径缺少归档描述"));
    }
    Ok(plan)
}

pub(crate) fn invalid(details: &str) -> BuilderError {
    CoreError::InvalidIndex {
        details: details.into(),
    }
    .into()
}
