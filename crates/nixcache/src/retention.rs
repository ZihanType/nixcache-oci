//! 最近上传策略。先提交逻辑移除，删除受控版本，再记录检查点。
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    sync::Arc,
    time::{Duration, Instant},
};

use nixcache_core::{
    CoreError, NarDigest, UploadLedger,
    retention::{ManagedArchive, retention_cutoff},
    timestamp,
};
use nixcache_ghcr::{
    ContentDigest, GitHubPackageVersion, GitHubPackagesClient, OciClient, OciError, OciTransport,
    RegistryCredentials, ReqwestTransport, client::PATH_PREFIX, create_tokio_reqwest_client,
};
use serde_json::json;
use time::UtcDateTime;

use crate::{
    cli::{GcArgs, GcReportFormat},
    error::BuilderError,
    gc_report::GcReport,
    init::check_scheduling,
    options::DEFAULT_BASELINE_TAG as TAG,
    production::{Production, publication_time},
    progress::Progress,
    receipt::trust,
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
        report.emit(json!({"event":"started", "retentionDays":args.retention_days, "snapshotRetentionDays":args.snapshot_retention_days, "dryRun":args.dry_run}));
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
    if args.max_deletions == 0 {
        return Err(invalid("回收上限必须为正"));
    }
    let days = args
        .retention_days
        .ok_or_else(|| invalid("缺少产物保留天数"))?;
    let snapshot_days = args
        .snapshot_retention_days
        .ok_or_else(|| invalid("缺少历史快照保留天数"))?;
    // 预览与执行均在访问注册表前核对两个期限，整轮使用同一时刻。
    let now = publication_time();
    let cutoff = retention_cutoff(now, days)?;
    let snapshot_cutoff = retention_cutoff(now, snapshot_days)?;
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
    check_scheduling(&oci).await?;
    let key = trust(None).await?;
    let progress = if args.report_format == GcReportFormat::Human {
        Progress::gc_stdout().with_transport(oci.transport().clone())
    } else {
        Progress::default()
    };
    let mut production = progress
        .wait("读取索引和账本", Production::load(&oci, &key, None))
        .await?;
    let versions = progress
        .wait(
            "枚举缓存包版本",
            inventory(&oci, &oci.github()?, production.digest()),
        )
        .await?;
    let ledger = &mut production.ledger;
    let corrected = confirm_publications(ledger, &versions)?;
    let entries = Arc::make_mut(&mut production.entries);
    let expired = ledger.expired_hashes(
        entries.iter().map(|(hash, entry)| (hash, entry.as_ref())),
        days,
        now,
    )?;
    let mut dirty = HashSet::new();
    let mut removed = Vec::new();
    for hash in &expired {
        let entry = entries
            .remove(hash)
            .ok_or_else(|| invalid("到期条目缺失"))?;
        let proof = entry
            .manifest
            .as_ref()
            .ok_or_else(|| invalid("条目缺少受控清单"))?;
        ledger.uploads.remove(hash);
        ledger.isolated.remove(hash);
        ledger.repaired.remove(hash);
        ledger
            .retired_paths
            .insert(proof.digest.clone(), entry.narinfo_meta.store_path.clone());
        dirty.insert(hash.shard_id());
        removed.push(entry);
    }
    let live = entries
        .values()
        .map(|entry| &entry.nar_digest)
        .collect::<HashSet<_>>();
    let paths = removed.iter().map(|entry| json!({
        "storePath":entry.narinfo_meta.store_path,"narDigest":entry.nar_digest,
        "storedBytes":entry.narinfo_meta.file_size, "shared":live.contains(&entry.nar_digest),
    })).collect::<Vec<_>>();
    let plan = progress
        .wait(
            "核实回收候选",
            candidates(
                &oci,
                &key,
                &mut production,
                &versions,
                cutoff,
                snapshot_cutoff,
            ),
        )
        .await?;
    let size = plan
        .paths
        .iter()
        .map(|candidate| {
            (
                &candidate.archive.nar_digest,
                candidate.archive.compressed_size,
            )
        })
        .collect::<HashMap<_, _>>()
        .values()
        .sum::<u64>();
    output.emit(
        json!({"policy":"last-uploaded","retentionDays":days,"snapshotRetentionDays":snapshot_days,
        "expiredEntries":paths.len(),"expiredPaths":paths,"candidateNarVersions":plan.paths.len(),
        "eligibleCompressedBytes":size, "candidateSnapshots":plan.history.len(),
        "dryRun":args.dry_run,"maxDeletions":args.max_deletions}),
    );
    if args.dry_run {
        return Ok(());
    }
    // 即使路径尚有引用，删除历史版本前也要先保存对应批次的校正结果，以便中断后重试。
    if !dirty.is_empty() || plan.orphans || (corrected && !plan.history.is_empty()) {
        production = progress
            .wait("提交过期路径退出", async {
                let staged = production.stage(&oci, dirty, now).await?;
                staged.commit(&oci).await?;
                let current = Production::load(&oci, &key, None).await?;
                if current.digest() != staged.digest {
                    return Err(invalid("生产入口已改变"));
                }
                Ok(current)
            })
            .await?;
        output.emit(json!({"event":"indexCommitted","expiredEntries":paths.len()}));
    }
    plan.reclaim(
        &oci,
        &key,
        production,
        args.max_deletions,
        output,
        &progress,
    )
    .await
}

pub(crate) fn invalid(details: &str) -> BuilderError {
    CoreError::InvalidIndex {
        details: details.into(),
    }
    .into()
}

type Registry = OciClient<ReqwestTransport>;
type Versions = BTreeMap<NarDigest, GitHubPackageVersion>;

fn confirm_publications(
    ledger: &mut UploadLedger,
    versions: &Versions,
) -> Result<bool, BuilderError> {
    if ledger.pending_commits.is_empty() {
        return Ok(false);
    }
    let mut confirmed = HashMap::new();
    for (at, source) in &ledger.pending_commits {
        let created = source
            .as_ref()
            .and_then(|digest| versions.get(digest))
            .and_then(|version| version.created_at.as_deref())
            .and_then(timestamp::parse)
            .ok_or_else(|| invalid("无法核实续期批次的生产提交时间"))?;
        // 服务端时间可能只有秒精度，不允许把原有的亚秒级起点向前移。
        let frozen = timestamp::parse(at).ok_or_else(|| invalid("无效续期批次时间"))?;
        confirmed.insert(at, timestamp::precise_offset(created.max(frozen)));
    }
    for at in ledger.uploads.values_mut().chain(&mut ledger.rebuilt_at) {
        if let Some(start) = confirmed.get(at) {
            at.clone_from(start);
        }
    }
    ledger.pending_commits.clear();
    Ok(true)
}

pub(crate) fn tags(version: &GitHubPackageVersion) -> &[String] {
    version
        .metadata
        .as_ref()
        .and_then(|m| m.container.as_ref())
        .and_then(|c| c.tags.as_deref())
        .expect("完整枚举已核对标签")
}

async fn inventory(
    oci: &Registry,
    api: &GitHubPackagesClient<ReqwestTransport>,
    digest: &str,
) -> Result<Versions, BuilderError> {
    let mut versions = BTreeMap::new();
    let mut current = false;
    for version in api.verified_versions().await? {
        if tags(&version).iter().any(|tag| tag == TAG) {
            current = version.name == digest;
        }
        if let Ok(hash) = NarDigest::parse(&version.name) {
            versions.insert(hash, version);
        }
    }
    if !current
        || oci
            .manifests()
            .get_with_digest(TAG)
            .await?
            .is_none_or(|(_, d)| d != digest)
    {
        return Err(invalid("版本列表与现行生产入口不符"));
    }
    Ok(versions)
}

struct Candidate {
    digest: NarDigest,
    id: Option<u64>,
    tag: String,
    archive: ManagedArchive,
}

#[derive(Default)]
struct Plan {
    paths: Vec<Candidate>,
    history: Vec<(NarDigest, Option<u64>)>,
    orphans: bool,
}

/// 未登记的路径受产物保留期限保护。额外标签、未验签的清单及现行生产引用不给予删除资格。
async fn candidates(
    oci: &Registry,
    key: &str,
    production: &mut Production,
    versions: &Versions,
    cutoff: UtcDateTime,
    snapshot_cutoff: UtcDateTime,
) -> Result<Plan, BuilderError> {
    let mut plan = Plan::default();
    let ledger = &mut production.ledger;
    let mut live = production
        .entries
        .values()
        .map(|e| e.nar_digest.clone())
        .collect::<HashSet<_>>();
    let renewed = ledger
        .rebuilt_at
        .as_deref()
        .and_then(timestamp::parse)
        .is_some_and(|at| at >= cutoff);
    let mut owned = Vec::new();
    for (digest, version) in versions {
        let old = version
            .created_at
            .as_deref()
            .and_then(timestamp::parse)
            .is_some_and(|date| date < cutoff);
        let [tag] = tags(version) else { continue };
        // 已发布路径由生产快照保护。即使同一路径重新压缩，也只允许核对清单自身的独立标签。
        if !tag.starts_with(PATH_PREFIX)
            || ledger.manifests.contains_key(digest) && !ledger.retired_paths.contains_key(digest)
        {
            continue;
        }
        let entry = match oci.paths().read(tag, key).await {
            Ok(Some(entry)) => entry,
            Ok(None) => return Err(invalid("版本列表中的路径标签无法读取")),
            Err(OciError::InvalidDescriptor { .. } | OciError::Core(_) | OciError::Json(_)) => {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if entry
            .manifest
            .as_ref()
            .is_none_or(|proof| &proof.digest != digest)
        {
            return Err(invalid("版本与路径清单摘要不符"));
        }
        let archive = ManagedArchive {
            nar_digest: entry.nar_digest,
            compressed_size: entry
                .narinfo_meta
                .file_size
                .ok_or_else(|| invalid("缺少归档大小"))?,
        };
        let path = entry.narinfo_meta.store_path;
        if let Some(retired) = ledger.retired_paths.get(digest) {
            if retired != &path || ledger.manifests.get(digest) != Some(&archive) {
                return Err(invalid("待回收记录与路径清单不符"));
            }
        } else if renewed || !old {
            live.insert(archive.nar_digest);
            continue;
        } else {
            ledger.retired_paths.insert(digest.clone(), path);
            ledger.manifests.insert(digest.clone(), archive.clone());
            plan.orphans = true;
        }
        owned.push(Candidate {
            digest: digest.clone(),
            id: Some(version.id),
            tag: tag.clone(),
            archive,
        });
    }
    plan.paths = owned
        .into_iter()
        .filter(|c| !live.contains(&c.archive.nar_digest))
        .collect();
    for digest in ledger.retired_paths.keys() {
        if !versions.contains_key(digest) {
            plan.paths.push(Candidate {
                digest: digest.clone(),
                id: None,
                tag: String::new(),
                archive: ledger.manifests[digest].clone(),
            });
        }
    }
    for digest in &ledger.history {
        if let Some(version) = versions.get(digest) {
            if !tags(version).is_empty()
                || version
                    .created_at
                    .as_deref()
                    .and_then(timestamp::parse)
                    .is_none_or(|date| date >= snapshot_cutoff)
            {
                continue;
            }
            // 即使账本有旧摘要，也必须能从注册表读取同包、同公钥的完整索引和账本。
            let pinned = ContentDigest::parse(digest.as_str())?;
            Production::load(oci, key, Some(&pinned)).await?;
            plan.history.push((digest.clone(), Some(version.id)));
        } else {
            plan.history.push((digest.clone(), None));
        }
    }
    Ok(plan)
}

impl Plan {
    async fn reclaim(
        &self,
        oci: &Registry,
        key: &str,
        mut production: Production,
        limit: usize,
        output: &mut GcReport,
        progress: &Progress,
    ) -> Result<(), BuilderError> {
        // 历史快照预留一成名额，两类候选均可使用对方的余量。
        let n = self
            .paths
            .len()
            .min(limit - self.history.len().min(limit / 10));
        let h = self.history.len().min(limit - n);
        let mut sizes = HashMap::new();
        let mut deleted = 0;
        let mut snapshots = 0;
        if n + h != 0 {
            let deletion = async {
                let mut removed = Vec::new();
                check_scheduling(oci).await?;
                let api = oci.github()?;
                let versions = inventory(oci, &api, production.digest()).await?;
                let mut requests = 0;
                for (digest, id, candidate) in self.paths[..n]
                    .iter()
                    .map(|c| (&c.digest, c.id, Some(c)))
                    .chain(self.history[..h].iter().map(|(d, id)| (d, *id, None)))
                {
                    if versions.get(digest).map(|v| v.id) != id {
                        return Err(invalid("回收前版本身份改变"));
                    }
                    let mut absent = id.is_none();
                    if id.is_some() {
                        // GitHub 删除请求串行间隔一秒，等待与网络调用使用同一传输计量。
                        if requests != 0 {
                            oci.transport().sleep(Duration::from_secs(1)).await;
                        }
                        if let Some(candidate) = candidate {
                            if tags(&versions[digest]) != [candidate.tag.as_str()]
                                || oci
                                    .paths()
                                    .read(&candidate.tag, key)
                                    .await?
                                    .and_then(|e| e.manifest)
                                    .is_none_or(|m| m.digest != *digest)
                            {
                                return Err(invalid("回收前路径清单发生变化"));
                            }
                        } else if !tags(&versions[digest]).is_empty() {
                            return Err(invalid("历史快照重新获得标签"));
                        }
                        if oci
                            .manifests()
                            .get_with_digest(TAG)
                            .await?
                            .is_none_or(|(_, d)| d != production.digest())
                        {
                            return Err(invalid("回收前生产入口改变"));
                        }
                        absent = !api.delete_verified_version(&versions[digest]).await?;
                        requests += 1;
                    }
                    let status = if absent { "already-absent" } else { "deleted" };
                    if let Some(candidate) = candidate {
                        if !absent {
                            deleted += 1;
                            sizes.insert(
                                &candidate.archive.nar_digest,
                                candidate.archive.compressed_size,
                            );
                        }
                        output.emit(json!({"event":"narResult","status":status,"narDigest":candidate.archive.nar_digest,
                        "manifestDigest":digest, "storedBytes":candidate.archive.compressed_size,
                        "storePaths":[production.ledger.retired_paths[digest]]}));
                    } else {
                        snapshots += usize::from(!absent);
                        output.emit(
                        json!({"event":"snapshotResult","status":status,"manifestDigest":digest}),
                    );
                    }
                    removed.push((digest, id));
                }
                let remaining = inventory(oci, &api, production.digest()).await?;
                let ids = remaining.values().map(|v| v.id).collect::<HashSet<_>>();
                for (digest, id) in removed {
                    if remaining.contains_key(digest)
                        || id.is_some_and(|n| ids.contains(&n))
                        || oci.manifests().exists_remote(digest.as_str()).await?
                    {
                        return Err(invalid("无法确认已回收版本消失"));
                    }
                    let ledger = &mut production.ledger;
                    if ledger.retired_paths.remove(digest).is_some() {
                        ledger.manifests.remove(digest);
                    }
                    ledger.history.remove(digest);
                }
                Ok(())
            };
            progress.wait("删除版本并复核", deletion).await?;
            progress
                .wait("提交回收检查点", async {
                    production
                        .stage(oci, HashSet::new(), publication_time())
                        .await?
                        .commit(oci)
                        .await
                })
                .await?;
        }
        output.emit(json!({"deletedNarVersions":deleted, "alreadyAbsentNarVersions":n-deleted,
            "pendingNarVersions":self.paths.len()-n, "deletedStoredBytes":sizes.values().sum::<u64>(),
            "deletedSnapshots":snapshots, "pendingSnapshots":self.history.len()-h,
            "physicalSpaceReclamation":"registry-controlled"}));
        Ok(())
    }
}
