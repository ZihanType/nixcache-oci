//! 最近上传策略。先提交逻辑移除，删除受控版本，再记录检查点。
use crate::display::elapsed;
use crate::error::builder_error;
use error2::prelude::*;
use nixcache_core::error::core_error;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::{self, Display, Formatter},
    slice::from_ref,
    sync::Arc,
    time::{Duration, Instant},
};

use nixcache_core::{
    NarDigest, PublicKey, StoreHash, Timestamp, UploadLedgerDraft,
    retention::{ManagedArchive, retention_cutoff},
};
use nixcache_ghcr::{
    ContentDigest, GitHubPackageVersion, GitHubPackagesClient, INDEX_TAG as TAG, OciClient,
    OciError, OciTag, OciTransport, ReqwestTransport, VersionId, client::PATH_PREFIX,
    create_tokio_reqwest_client,
};
use time::UtcDateTime;

use crate::{
    cli::{DeletionLimit, GcArgs, GcOperation, GcPolicy, GcReportFormat},
    error::BuilderError,
    gc_report::{Event, ExpiredPath, GcReport, Status},
    init::check_scheduling,
    inputs::Inputs,
    production::{Production, ProductionDraft, publication_time},
    progress::Progress,
};

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum RetentionError {
    #[error2(display("回收归档字节合计溢出"))]
    BytesOverflow { backtrace: Backtrace },
    #[error2(display("回收版本计数与计划不符"))]
    Count { backtrace: Backtrace },
    #[error2(display("到期条目缺失，路径哈希 {hash}"))]
    MissingExpired {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("条目缺少受控清单，路径哈希 {hash}"))]
    MissingManifest {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("生产入口已改变，预期 {expected}，实际 {actual}"))]
    ChangedProduction {
        expected: ContentDigest,
        actual: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("无法核实 {value} 续期批次的生产提交时间"))]
    UnknownPublication { value: String, backtrace: Backtrace },
    #[error2(display("无效续期批次时间 {value}"))]
    InvalidTimestamp { value: String, backtrace: Backtrace },
    #[error2(display("版本列表与生产入口 {digest} 不符"))]
    VersionMismatch {
        digest: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("版本列表中的路径标签 {tag} 无法读取"))]
    MissingTag { tag: OciTag, backtrace: Backtrace },
    #[error2(display("路径清单摘要不符，预期 {expected}，实际 {actual:?}"))]
    DigestMismatch {
        expected: NarDigest,
        actual: Option<NarDigest>,
        backtrace: Backtrace,
    },
    #[error2(display("路径清单 {digest} 缺少归档大小"))]
    MissingSize {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("待回收记录与路径清单 {digest} 不符"))]
    PendingMismatch {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("清单 {digest} 回收前版本身份改变，预期 {expected:?}，实际 {actual:?}"))]
    ChangedIdentity {
        digest: NarDigest,
        expected: Option<VersionId>,
        actual: Option<VersionId>,
        backtrace: Backtrace,
    },
    #[error2(display("回收前路径清单 {digest} 发生变化"))]
    ChangedManifest {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("历史快照 {digest} 重新获得标签"))]
    TaggedSnapshot {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("回收前生产入口改变，预期 {digest}"))]
    ChangedBeforeDelete {
        digest: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("无法确认已回收版本消失，{value}"))]
    DeletionUnconfirmed {
        value: VerificationFailures,
        backtrace: Backtrace,
    },
}

#[derive(Debug)]
pub struct VerificationFailures(Vec<(NarDigest, Option<OciError>)>);

impl Display for VerificationFailures {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for (digest, error) in &self.0 {
            match error {
                Some(error) => writeln!(
                    f,
                    "{digest} 复核请求失败，{}",
                    error.backtrace().error_message()
                )?,
                None => writeln!(f, "{digest} 仍在版本列表或可读取")?,
            }
        }
        Ok(())
    }
}

pub async fn run_retained_gc(args: &GcArgs, ctx: &Inputs) -> Result<(), BuilderError> {
    let (repo, registry, credentials) = args
        .oci
        .authenticated(&args.auth)
        .context(builder_error::Cli2)?;
    let oci = create_tokio_reqwest_client(&registry, &repo, credentials, true, ctx.transport())
        .context(builder_error::Oci2)?;
    let (policy, dry_run) = match &args.operation {
        GcOperation::CheckPermissions => {
            check_scheduling(&oci).await.attach()?;
            oci.retention()
                .check_delete_permission()
                .await
                .context(builder_error::Oci2)?;
            return Ok(());
        }
        GcOperation::DryRun(policy) => (policy, true),
        GcOperation::Apply(policy) => (policy, false),
    };
    let started = Instant::now();
    let mut report = GcReport::new(policy.report_format, policy.report_file.as_deref())
        .context(builder_error::Io2)?;
    if policy.report_format == GcReportFormat::Human {
        report.emit(Event::Started {
            retention_days: policy.retention_days.get(),
            snapshot_retention_days: policy.snapshot_retention_days.get(),
            dry_run,
        });
    }
    let result = retained_gc(policy, dry_run, oci, &mut report, ctx)
        .await
        .attach();
    if policy.report_format == GcReportFormat::Human {
        Progress::gc_stdout().message(&format!(
            "回收{}：总用时 {} 秒",
            if result.is_ok() { "结束" } else { "失败" },
            elapsed(started.elapsed())
        ));
    }
    report.finish(result.is_ok());
    result
}

async fn retained_gc(
    policy: &GcPolicy,
    dry_run: bool,
    oci: Registry,
    output: &mut GcReport,
    ctx: &Inputs,
) -> Result<(), BuilderError> {
    let days = policy.retention_days.get();
    let snapshot_days = policy.snapshot_retention_days.get();
    // 预览与执行均在访问注册表前核对两个期限，整轮使用同一时刻。
    let now = publication_time();
    let cutoff = retention_cutoff(now, days).context(builder_error::Core2)?;
    let snapshot_cutoff = retention_cutoff(now, snapshot_days).context(builder_error::Core2)?;
    let key = ctx.public_key().context(builder_error::Cli2)?.to_owned();
    check_scheduling(&oci).await.attach()?;
    let progress = if policy.report_format == GcReportFormat::Human {
        Progress::gc_stdout()
            .with_file(ctx.progress_file.clone())
            .with_transport(oci.transport().clone())
    } else {
        Progress::default()
    };
    let mut production = progress
        .wait("读取索引和账本", Production::load(&oci, &key, None))
        .await
        .attach()?
        .into_draft();
    let versions = progress
        .wait(
            "枚举缓存包版本",
            inventory(
                &oci,
                &oci.github().context(builder_error::Oci2)?,
                production.digest(),
            ),
        )
        .await
        .attach()?;
    let ledger = &mut production.ledger;
    let corrected = confirm_publications(ledger, &versions).attach()?;
    let entries = Arc::make_mut(&mut production.entries);
    let expired = ledger
        .expired_hashes(
            entries.iter().map(|(hash, entry)| (hash, entry.as_ref())),
            days,
            now,
        )
        .context(builder_error::Core2)?;
    let mut dirty = HashSet::new();
    let mut removed = Vec::new();
    for hash in &expired {
        let entry = entries
            .remove(hash)
            .ok_or_else(|| retention_error::MissingExpired2 { hash: hash.clone() }.build())
            .context(builder_error::Retention2)?;
        let proof = entry
            .manifest
            .as_ref()
            .ok_or_else(|| retention_error::MissingManifest2 { hash: hash.clone() }.build())
            .context(builder_error::Retention2)?;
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
    let expired_paths = removed
        .iter()
        .map(|entry| ExpiredPath {
            store_path: entry.narinfo_meta.store_path.to_string(),
            nar_digest: entry.nar_digest.clone(),
            stored_bytes: entry.narinfo_meta.file_size.map(|n| n.get()),
            shared: live.contains(&entry.nar_digest),
        })
        .collect::<Vec<_>>();
    let expired_entries = expired_paths.len();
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
        .await
        .attach()?;
    let size = plan
        .paths
        .iter()
        .map(|candidate| {
            (
                &candidate.archive.nar_digest,
                candidate.archive.compressed_size.get(),
            )
        })
        .collect::<HashMap<_, _>>()
        .values()
        .copied()
        .map(u128::from)
        .try_fold(0u128, u128::checked_add)
        .context(retention_error::BytesOverflow2)
        .context(builder_error::Retention2)?;
    output.emit(Event::Plan {
        retention_days: days,
        snapshot_retention_days: snapshot_days,
        expired_paths,
        candidate_nar_versions: plan.paths.len(),
        eligible_compressed_bytes: size,
        candidate_snapshots: plan.history.len(),
        dry_run,
        max_deletions: policy.max_deletions.get(),
    });
    if dry_run {
        return Ok(());
    }
    // 即使路径尚有引用，删除历史版本前也要先保存对应批次的校正结果，以便中断后重试。
    if !dirty.is_empty() || plan.orphans || (corrected && !plan.history.is_empty()) {
        production = progress
            .wait("提交过期路径退出", async {
                let staged = production.stage(&oci, dirty, now).await.attach()?;
                staged.commit(&oci).await.attach()?;
                let current = Production::load(&oci, &key, None).await.attach()?;
                if current.digest() != staged.digest() {
                    return Err(retention_error::ChangedProduction2 {
                        expected: staged.digest().clone(),
                        actual: current.digest().to_owned(),
                    }
                    .build()
                    .context(builder_error::Retention2));
                }
                Ok(current.into_draft())
            })
            .await
            .attach()?;
        output.emit(Event::IndexCommitted { expired_entries });
    }
    plan.reclaim(
        &oci,
        &key,
        production,
        policy.max_deletions,
        output,
        &progress,
    )
    .await
    .attach()
}

type Registry = OciClient<ReqwestTransport>;
type Versions = BTreeMap<NarDigest, GitHubPackageVersion>;

fn confirm_publications(
    ledger: &mut UploadLedgerDraft,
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
            .and_then(GitHubPackageVersion::created_at)
            .ok_or_else(|| {
                retention_error::UnknownPublication2 {
                    value: at.to_string(),
                }
                .build()
            })
            .context(builder_error::Retention2)?;
        // 服务端时间可能只有秒精度，不允许把原有的亚秒级起点向前移。
        let start = Timestamp::precise(created.max(at.utc()))
            .context(core_error::Type2)
            .context(builder_error::Core2)?;
        if start.utc() > ledger.updated.utc() {
            ledger.updated = start.clone();
        }
        confirmed.insert(at, start);
    }
    for at in ledger.uploads.values_mut().chain(&mut ledger.rebuilt_at) {
        if let Some(start) = confirmed.get(at) {
            at.clone_from(start);
        }
    }
    ledger.pending_commits.clear();
    Ok(true)
}

async fn inventory(
    oci: &Registry,
    api: &GitHubPackagesClient<ReqwestTransport>,
    digest: &ContentDigest,
) -> Result<Versions, BuilderError> {
    let mut versions = BTreeMap::new();
    let mut current = false;
    for version in api.verified_versions().await.context(builder_error::Oci2)? {
        if version.tags().iter().any(|tag| tag == &TAG) {
            current = ContentDigest::from(version.digest()) == *digest;
        }
        versions.insert(version.digest().clone(), version);
    }
    if !current
        || oci
            .manifests()
            .get_with_digest(&TAG)
            .await
            .context(builder_error::Oci2)?
            .is_none_or(|raw| raw.digest() != digest)
    {
        return Err(retention_error::VersionMismatch2 {
            digest: digest.clone(),
        }
        .build()
        .context(builder_error::Retention2));
    }
    Ok(versions)
}

struct Candidate {
    digest: NarDigest,
    version: Option<(VersionId, OciTag)>,
    archive: ManagedArchive,
}

#[derive(Default)]
struct Plan {
    paths: Vec<Candidate>,
    history: Vec<(NarDigest, Option<VersionId>)>,
    orphans: bool,
}

/// 未登记的路径受产物保留期限保护。额外标签、未验签的清单及现行生产引用不给予删除资格。
async fn candidates(
    oci: &Registry,
    key: &PublicKey,
    production: &mut ProductionDraft,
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
        .as_ref()
        .is_some_and(|at| at.utc() >= cutoff);
    let mut owned = Vec::new();
    for (digest, version) in versions {
        let old = version.created_at().is_some_and(|date| date < cutoff);
        let [tag] = version.tags() else { continue };
        // 已发布路径由生产快照保护。即使同一路径重新压缩，也只允许核对清单自身的独立标签。
        if !tag.as_str().starts_with(PATH_PREFIX)
            || ledger.manifests.contains_key(digest) && !ledger.retired_paths.contains_key(digest)
        {
            continue;
        }
        let entry = match oci.paths().read(tag, key).await.attach() {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                return Err(retention_error::MissingTag2 { tag: tag.clone() }
                    .build()
                    .context(builder_error::Retention2));
            }
            Err(
                OciError::InvalidDescriptor { .. } | OciError::Core { .. } | OciError::Json { .. },
            ) => {
                continue;
            }
            Err(error) => return Err(error.context(builder_error::Oci2)),
        };
        if entry
            .manifest
            .as_ref()
            .is_none_or(|proof| &proof.digest != digest)
        {
            return Err(retention_error::DigestMismatch2 {
                expected: digest.clone(),
                actual: entry.manifest.as_ref().map(|m| m.digest.clone()),
            }
            .build()
            .context(builder_error::Retention2));
        }
        let archive = ManagedArchive::try_new(
            entry.nar_digest.clone(),
            entry
                .narinfo_meta
                .file_size
                .ok_or_else(|| {
                    retention_error::MissingSize2 {
                        digest: digest.clone(),
                    }
                    .build()
                })
                .context(builder_error::Retention2)?
                .get(),
        )
        .context(builder_error::Core2)?;
        let path = entry.narinfo_meta.store_path.clone();
        if let Some(retired) = ledger.retired_paths.get(digest) {
            if retired != &path || ledger.manifests.get(digest) != Some(&archive) {
                return Err(retention_error::PendingMismatch2 {
                    digest: digest.clone(),
                }
                .build()
                .context(builder_error::Retention2));
            }
        } else if renewed || !old {
            live.insert(archive.nar_digest.clone());
            continue;
        } else {
            ledger.retired_paths.insert(digest.clone(), path);
            ledger.manifests.insert(digest.clone(), archive.clone());
            plan.orphans = true;
        }
        owned.push(Candidate {
            digest: digest.clone(),
            version: Some((version.id(), tag.clone())),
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
                version: None,
                archive: ledger.manifests[digest].clone(),
            });
        }
    }
    for digest in &ledger.history {
        if let Some(version) = versions.get(digest) {
            if !version.tags().is_empty()
                || version
                    .created_at()
                    .is_none_or(|date| date >= snapshot_cutoff)
            {
                continue;
            }
            // 即使账本有旧摘要，也必须能从注册表读取同包、同公钥的完整索引和账本。
            let pinned = ContentDigest::from(digest);
            let historical = Production::load(oci, key, Some(&pinned)).await.attach()?;
            if historical.digest() != &pinned {
                return Err(retention_error::VersionMismatch2 { digest: pinned }
                    .build()
                    .context(builder_error::Retention2));
            }
            plan.history.push((digest.clone(), Some(version.id())));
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
        key: &PublicKey,
        mut production: ProductionDraft,
        limit: DeletionLimit,
        output: &mut GcReport,
        progress: &Progress,
    ) -> Result<(), BuilderError> {
        // 历史快照预留一成名额，两类候选均可使用对方的余量。
        let limit = limit.get();
        let n = self.paths.len().min(
            limit
                .checked_sub(self.history.len().min(limit.div_euclid(10)))
                .context(retention_error::Count2)
                .context(builder_error::Retention2)?,
        );
        let h = self.history.len().min(
            limit
                .checked_sub(n)
                .context(retention_error::Count2)
                .context(builder_error::Retention2)?,
        );
        let mut sizes = HashMap::new();
        let mut deleted = 0usize;
        let mut snapshots = 0usize;
        if n != 0 || h != 0 {
            let deletion = async {
                let mut removed = Vec::new();
                check_scheduling(oci).await.attach()?;
                let api = oci.github().context(builder_error::Oci2)?;
                let versions = inventory(oci, &api, production.digest()).await.attach()?;
                let mut requests = 0usize;
                for (digest, id, candidate) in self.paths[..n]
                    .iter()
                    .map(|c| (&c.digest, c.version.as_ref().map(|(id, _)| *id), Some(c)))
                    .chain(self.history[..h].iter().map(|(d, id)| (d, *id, None)))
                {
                    let actual = versions.get(digest).map(GitHubPackageVersion::id);
                    if actual != id {
                        return Err(retention_error::ChangedIdentity2 {
                            digest: digest.clone(),
                            expected: id,
                            actual,
                        }
                        .build()
                        .context(builder_error::Retention2));
                    }
                    let mut absent = id.is_none();
                    if id.is_some() {
                        // GitHub 删除请求串行间隔一秒，等待与网络调用使用同一传输计量。
                        if requests != 0 {
                            oci.transport().sleep(Duration::from_secs(1)).await;
                        }
                        if let Some((_, tag)) = candidate.and_then(|c| c.version.as_ref()) {
                            if versions[digest].tags() != from_ref(tag)
                                || oci
                                    .paths()
                                    .read(tag, key)
                                    .await
                                    .context(builder_error::Oci2)?
                                    .and_then(|e| e.manifest.clone())
                                    .is_none_or(|m| m.digest != *digest)
                            {
                                return Err(retention_error::ChangedManifest2 {
                                    digest: digest.clone(),
                                }
                                .build()
                                .context(builder_error::Retention2));
                            }
                        } else if !versions[digest].tags().is_empty() {
                            return Err(retention_error::TaggedSnapshot2 {
                                digest: digest.clone(),
                            }
                            .build()
                            .context(builder_error::Retention2));
                        }
                        if oci
                            .manifests()
                            .get_with_digest(&TAG)
                            .await
                            .context(builder_error::Oci2)?
                            .is_none_or(|raw| raw.digest() != production.digest())
                        {
                            return Err(retention_error::ChangedBeforeDelete2 {
                                digest: production.digest().clone(),
                            }
                            .build()
                            .context(builder_error::Retention2));
                        }
                        absent = !api
                            .delete_verified_version(&versions[digest])
                            .await
                            .context(builder_error::Oci2)?;
                        requests = requests
                            .checked_add(1)
                            .context(retention_error::Count2)
                            .context(builder_error::Retention2)?;
                    }
                    let status = if absent {
                        Status::AlreadyAbsent
                    } else {
                        Status::Deleted
                    };
                    if let Some(candidate) = candidate {
                        if !absent {
                            deleted = deleted
                                .checked_add(1)
                                .context(retention_error::Count2)
                                .context(builder_error::Retention2)?;
                            sizes.insert(
                                &candidate.archive.nar_digest,
                                candidate.archive.compressed_size.get(),
                            );
                        }
                        output.emit(Event::NarResult {
                            status,
                            nar_digest: candidate.archive.nar_digest.clone(),
                            manifest_digest: digest.clone(),
                            stored_bytes: candidate.archive.compressed_size.get(),
                            store_paths: vec![production.ledger.retired_paths[digest].to_string()],
                        });
                    } else {
                        snapshots = snapshots
                            .checked_add(usize::from(!absent))
                            .context(retention_error::Count2)
                            .context(builder_error::Retention2)?;
                        output.emit(Event::SnapshotResult {
                            status,
                            manifest_digest: digest.clone(),
                        });
                    }
                    removed.push((digest, id));
                }
                let remaining = inventory(oci, &api, production.digest()).await.attach()?;
                let ids = remaining
                    .values()
                    .map(GitHubPackageVersion::id)
                    .collect::<HashSet<_>>();
                // 复核互相独立。全部版本都确认消失后，才修改待回收记录并提交检查点。
                let mut failures = Vec::new();
                for &(digest, id) in &removed {
                    let present =
                        remaining.contains_key(digest) || id.is_some_and(|n| ids.contains(&n));
                    match oci
                        .manifests()
                        .exists_remote(&ContentDigest::from(digest))
                        .await
                        .attach()
                    {
                        Ok(false) if !present => {}
                        Ok(_) => failures.push((digest.clone(), None)),
                        Err(error) => failures.push((digest.clone(), Some(error))),
                    }
                }
                if !failures.is_empty() {
                    return Err(retention_error::DeletionUnconfirmed2 {
                        value: VerificationFailures(failures),
                    }
                    .build()
                    .context(builder_error::Retention2));
                }
                for (digest, _) in removed {
                    let ledger = &mut production.ledger;
                    if ledger.retired_paths.remove(digest).is_some() {
                        ledger.manifests.remove(digest);
                    }
                    ledger.history.remove(digest);
                }
                Ok(())
            };
            progress.wait("删除版本并复核", deletion).await.attach()?;
            progress
                .wait("提交回收检查点", async {
                    production
                        .stage(oci, HashSet::new(), publication_time())
                        .await
                        .attach()?
                        .commit(oci)
                        .await
                        .attach()
                })
                .await
                .attach()?;
        }
        output.emit(Event::Finished {
            deleted_nar_versions: deleted,
            already_absent_nar_versions: n
                .checked_sub(deleted)
                .context(retention_error::Count2)
                .context(builder_error::Retention2)?,
            pending_nar_versions: self
                .paths
                .len()
                .checked_sub(n)
                .context(retention_error::Count2)
                .context(builder_error::Retention2)?,
            deleted_stored_bytes: sizes
                .values()
                .copied()
                .map(u128::from)
                .try_fold(0u128, u128::checked_add)
                .context(retention_error::BytesOverflow2)
                .context(builder_error::Retention2)?,
            deleted_snapshots: snapshots,
            pending_snapshots: self
                .history
                .len()
                .checked_sub(h)
                .context(retention_error::Count2)
                .context(builder_error::Retention2)?,
        });
        Ok(())
    }
}
