//! 冻结后的验收来源是经过附件认证、原生产清单摘要和逐路径签名核对的原始回执。
use crate::workflow::workflow_error;
use error2::prelude::*;
use nixcache_core::PublicKey;
use nixcache_core::cli_result;
use nixcache_core::signature::fingerprint;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    result,
    time::Instant,
};

#[cfg(feature = "test-ghcr")]
use crate::fixtures;

pub(crate) mod archives;
pub(crate) mod cache;
mod checks;
mod repair;

use crate::workflow::WorkflowError;
use clap::{Subcommand, ValueEnum};

#[cfg(test)]
use nixcache_core::json::from_slice;

use nixcache_core::{
    BuildRound, FrozenAt, NarInfo, Repository, RunAttempt, RunId, SnapshotId, StoreHash, SystemArch,
};
use nixcache_ghcr::create_tokio_reqwest_client;
use serde::{Deserialize, Serialize};
use serde_json::{to_string, to_vec};
use time::{Duration, UtcDateTime};

use self::{
    archives::{Downloads, Selection},
    checks::{Identity, Inspection, ManagedArchive},
};
use crate::{
    artifact::{Purpose, Run, open_round, seal_diagnostic},
    init::check_private_package,
    inputs::Inputs,
    options::{AuthTokenArgs, OciTargetArgs},
    production::{Prepared, Production},
    receipt::{Submission, check_content, check_entry, content, official_signature},
    round::restore_snapshot,
};

type Result<T> = result::Result<T, WorkflowError>;

#[derive(Debug, Subcommand)]
pub enum Operation {
    /// 从原始快照只读验收，摘要仅输出统计值
    Verify {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: BuildRound,
        /// 私有错误详情只可进入新建的加密诊断附件
        #[arg(long)]
        diagnostics: Option<PathBuf>,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 独立修复工作流复核验收缺失，补建原清单并按归档隔离仍失效的路径
    Repair {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        diagnostics: PathBuf,
        #[arg(long)]
        source_run: RunId,
        #[arg(long)]
        source_attempt: RunAttempt,
        /// 仅核实所有原故障已消除并领取一次自动复验，不修改归档或隔离状态
        #[arg(long)]
        claim_retry: bool,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 以修复身份列出仍在窗口内、已解除隔离的原运行
    Retries {
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 手动复核灾备后的清单故障，不接受旧快照或任务
    RepairRecovered {
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 只读核对原始附件和首次冻结时间，输出可公开的验收范围
    Restore {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: BuildRound,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Manual,
    Bootstrap,
    Rollout,
    Daily,
    Catchup,
    History,
    Regular,
    Covered,
}

impl Reason {
    pub(crate) fn full(self) -> bool {
        !matches!(self, Self::Regular | Self::Covered)
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Level {
    Full,
    Incremental,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Stats {
    reason: Reason,
    level: Level,
    round: BuildRound,
    frozen_at: FrozenAt,
    attempts: BTreeMap<SystemArch, RunAttempt>,
    platforms: usize,
    partial_platforms: usize,
    failed: bool,
    peak_bytes: u64,
    archives: usize,
    private_paths: usize,
    changed: usize,
    private_count: usize,
    dependency_only: Vec<SystemArch>,
    complete: bool,
    #[serde(flatten)]
    timing: Timing,
    #[serde(skip_serializing_if = "Option::is_none")]
    faults: Option<Faults>,
}

#[derive(Serialize)]
struct Faults {
    missing: usize,
    authentication: usize,
    timeout: usize,
    transient: usize,
    conflict: usize,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct Timing {
    snapshot_ms: u128,
    heads_ms: u128,
    stream_bytes: u64,
    proxy_bytes: u64,
    stream_ms: u128,
    probe_ms: u128,
    runtime_ms: u128,
    blob_checks: usize,
    manifest_checks: usize,
}

use crate::workflow::{Causes, Failure};
pub use checks::Evidence;
pub use repair::RepairFailures;

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Diagnostic {
    Archives {
        evidence: Evidence,
        recovery: Option<RecoveryDetail>,
    },
    Failure {
        category: Failure,
        causes: Causes,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryDetail {
    category: Failure,
    causes: Causes,
}

impl Diagnostic {
    fn from_error(error: &WorkflowError) -> Self {
        if let WorkflowError::Archives {
            source: evidence, ..
        } = error
        {
            return Self::Archives {
                evidence: evidence.as_ref().clone(),
                recovery: None,
            };
        }
        if let WorkflowError::ArchiveRecovery {
            evidence, source, ..
        } = error
        {
            return Self::Archives {
                evidence: evidence.clone(),
                recovery: Some(RecoveryDetail {
                    category: source.as_ref().into(),
                    causes: Causes::capture(source),
                }),
            };
        }
        Self::Failure {
            category: error.into(),
            causes: Causes::capture(error),
        }
    }
}

/// 各平台的实际工作始终保留在回执中。验收和恢复只使用生产清单选中的归档。
struct Acceptance {
    submissions: Vec<Submission>,
    prepared: Prepared,
}

pub(crate) struct SnapshotInput {
    pub key: PublicKey,
    pub prepared: Prepared,
    pub reason: Reason,
    pub official: BTreeMap<StoreHash, String>,
    pub repo: Repository,
    pub run: RunId,
    pub attempt: BuildRound,
    pub expected: usize,
    pub failed: bool,
    pub submissions: Vec<Submission>,
    pub snapshot_digest: SnapshotId,
}

#[must_use]
pub(crate) struct Snapshot {
    key: PublicKey,
    full: bool,
    downloads: Downloads,
    archives: BTreeMap<StoreHash, ManagedArchive>,
    acceptance: Acceptance,
    official: HashMap<StoreHash, NarInfo>,
    stats: Stats,
    identity: Identity,
}

impl Snapshot {
    pub(crate) fn submissions(&self) -> &[Submission] {
        &self.acceptance.submissions
    }
    pub(crate) fn prepared(&self) -> &Prepared {
        &self.acceptance.prepared
    }
    pub(crate) fn key(&self) -> &PublicKey {
        &self.key
    }

    pub(crate) fn try_new(input: SnapshotInput) -> Result<Self> {
        let SnapshotInput {
            key,
            prepared,
            reason,
            official: official_bodies,
            repo,
            run,
            attempt,
            expected,
            failed,
            submissions,
            snapshot_digest,
        } = input;
        let frozen_at = prepared.frozen_at();
        let start = frozen_at.utc();
        let now = UtcDateTime::now();
        // 仅回环测试可快进验收时钟，不能倒退或更改实际冻结时刻。
        #[cfg(feature = "test-ghcr")]
        let now = match fixtures::get().test_verify_at {
            Some(at) => {
                now.max(UtcDateTime::from_unix_timestamp(at).context(workflow_error::Time2)?)
            }
            None => now,
        };
        // 独立验收只在第一次冻结后的 24 小时内有效，补写记录不会更改这个时间。
        if now < start
            || start
                .checked_add(Duration::hours(24))
                .is_some_and(|end| now >= end)
        {
            return workflow_error::Window2.fail();
        }
        let entries = prepared.selected();
        let mut archives = BTreeMap::new();
        let mut incoming = HashMap::new();
        let mut probes = HashSet::new();
        let mut attempts = BTreeMap::new();
        for submission in &submissions {
            attempts.insert(
                submission.receipt.system,
                submission.receipt.origin.run_attempt,
            );
            let capture = &submission.capture;
            if !probes.insert(
                capture
                    .probe
                    .clone()
                    .context(workflow_error::VerificationProbe2)?,
            ) {
                return workflow_error::DuplicateProbe2.fail();
            }
            // 加密原件保留各平台实际上传结果，验收只使用统一提交选中的路径和归档。
            for item in &capture.paths {
                let hash = item.path.hash().clone();
                let message = content(item);
                check_content(&mut incoming, &hash, &message).context(workflow_error::Builder2)?;
                if let Some(entry) = entries.get(&hash) {
                    check_entry(entry, &message, &key, submission.receipt.system)
                        .context(workflow_error::Builder2)?;
                    let archive = ManagedArchive::try_from(entry).attach()?;
                    archives.insert(hash.clone(), archive);
                } else if capture.private.contains_key(&hash) {
                    return workflow_error::MissingPrivate2.fail();
                }
            }
        }
        if entries.keys().any(|hash| !incoming.contains_key(hash)) {
            return workflow_error::Scope2.fail();
        }
        let mut selection = Selection::default();
        for submission in &submissions {
            selection
                .include(submission, entries)
                .context(workflow_error::Builder2)?;
        }
        let full = reason.full();
        let changed = prepared.changed();
        // 原快照仍逐路径核实选定版本；增量只为变化和各平台探针读取远端实物。
        if !full {
            archives.retain(|hash, _| changed.contains(hash) || selection.is_probe(hash));
        }
        let downloads = selection
            .select(entries, changed, full)
            .context(workflow_error::Builder2)?;
        let mut official = HashMap::new();
        let mut required = BTreeSet::new();
        if full {
            for submission in &submissions {
                for path in &submission.capture.runtime {
                    let hash = path.hash().clone();
                    if !entries.contains_key(&hash) {
                        required.insert(hash);
                    }
                }
            }
        }
        if required.iter().ne(official_bodies.keys()) {
            return workflow_error::OfficialScope2.fail();
        }
        for (hash, body) in &official_bodies {
            let info = NarInfo::parse(body).context(workflow_error::NarInfo2)?;
            let message = fingerprint(
                &info.store_path,
                &info.nar_hash,
                info.nar_size,
                &info.references,
            );
            if incoming.get(hash) != Some(&message)
                || official_signature(&message, &info.signatures).is_none()
                || info.file_size.is_none()
                || info.file_hash.is_none()
            {
                return workflow_error::OfficialSignature2.fail();
            }
            official.insert(hash.clone(), info);
        }
        let partial = submissions
            .iter()
            .filter(|s| s.capture.partial.is_some())
            .count();
        let dependency_only = submissions
            .iter()
            .filter(|s| s.capture.roots.is_empty())
            .map(|s| s.receipt.system)
            .collect::<Vec<_>>();
        let peak_bytes = selection
            .peak_bytes
            .checked_add(downloads.shared_bytes)
            .context(workflow_error::SpaceOverflow2)?;
        let level = if full {
            Level::Full
        } else {
            Level::Incremental
        };
        let stats = Stats {
            reason,
            level,
            round: attempt,
            frozen_at,
            attempts,
            platforms: submissions.len(),
            partial_platforms: partial,
            failed,
            peak_bytes,
            archives: downloads
                .count()
                .context(workflow_error::StatisticsOverflow2)?,
            private_paths: entries.len(),
            changed: changed.len(),
            private_count: selection.archive_count(),
            dependency_only,
            complete: !failed && partial == 0 && submissions.len() == expected,
            timing: Timing::default(),
            faults: None,
        };
        Ok(Snapshot {
            key,
            full,
            downloads,
            archives,
            identity: Identity::new(repo, run, attempt, snapshot_digest, frozen_at, level),
            acceptance: Acceptance {
                submissions,
                prepared,
            },
            official,
            stats,
        })
    }

    pub(crate) fn check_published(&self, published: &Production) -> Result<()> {
        let prepared = self.prepared();
        prepared
            .check_published(published)
            .context(workflow_error::Builder2)?;
        for submission in self.submissions() {
            for item in &submission.capture.paths {
                let hash = item.path.hash().clone();
                if published.is_isolated(&hash)
                    || published.entries.get(&hash).map(AsRef::as_ref)
                        != prepared.selected().get(&hash)
                {
                    return workflow_error::PublishedEntry2.fail();
                }
            }
        }
        Ok(())
    }

    async fn verify(
        mut self,
        session: &Run<'_>,
        auth: AuthTokenArgs,
        start: Instant,
    ) -> Result<Stats> {
        let target =
            OciTargetArgs::from_target(session.target.as_ref()).context(workflow_error::Cli2)?;
        let (repo, registry, credentials) =
            target.authenticated(&auth).context(workflow_error::Cli2)?;
        let oci = create_tokio_reqwest_client(
            &registry,
            &repo,
            credentials,
            false,
            session.inputs.transport(),
        )
        .context(workflow_error::Oci2)?;
        check_private_package(&oci)
            .await
            .context(workflow_error::Builder2)?;
        // 即使生产标签已切换，也只读取首次冻结的生产清单，核实全部分片、账本及捕获路径。
        let published = Production::load(&oci, &self.key, Some(self.prepared().digest()))
            .await
            .context(workflow_error::Builder2)?;
        self.check_published(&published).attach()?;
        self.stats.timing.snapshot_ms = start.elapsed().as_millis();
        let head = Instant::now();
        let mut inspection = Inspection::inspect(
            self.identity,
            &oci,
            &self.key,
            &self.archives,
            &mut self.stats,
        )
        .await;
        self.stats.timing.heads_ms = head.elapsed().as_millis();
        self.stats.timing.stream_bytes = 0;
        self.stats.timing.proxy_bytes = 0;
        inspection
            .ensure_clean(&mut self.stats)
            .context(workflow_error::Archives2)?;
        let download = Instant::now();
        let bytes = self
            .downloads
            .verify(&oci, |digest, error| {
                inspection.download_error(digest, error);
            })
            .await
            .context(workflow_error::Builder2)?;
        self.stats.timing.stream_bytes = bytes;
        self.stats.timing.stream_ms = download.elapsed().as_millis();
        inspection
            .ensure_clean(&mut self.stats)
            .context(workflow_error::Archives2)?;
        let result = cache::recover(
            &self.key,
            &self.acceptance,
            self.full,
            self.official,
            oci,
            &mut self.stats,
            |digest, failure| inspection.blob_error(digest, failure),
        )
        .await
        .attach();
        match (inspection.ensure_clean(&mut self.stats), result) {
            (Ok(()), Ok(())) => Ok(self.stats),
            (Ok(()), Err(error)) => Err(error),
            (Err(evidence), Ok(())) => Err(evidence.context(workflow_error::Archives2)),
            (Err(evidence), Err(source)) => {
                Err(source.context(workflow_error::ArchiveRecovery2 { evidence }))
            }
        }
    }
}

async fn restore(session: &Run<'_>, input: &Path, round: BuildRound) -> Result<Snapshot> {
    let raw =
        open_round(session, input, Purpose::Snapshot, round).context(workflow_error::Artifact2)?;
    restore_snapshot(
        session,
        &raw,
        round,
        session.id().context(workflow_error::Artifact2)?,
        session.attempt().context(workflow_error::Artifact2)?,
    )
    .attach()
}

async fn execute(operation: Operation, session: &Run<'_>) -> Result<()> {
    match operation {
        Operation::Verify {
            input, round, auth, ..
        } => {
            let start = Instant::now();
            let snapshot = restore(session, &input, round).await.attach()?;
            let stats = snapshot.verify(session, auth, start).await.attach()?;
            cli_result!("{}", to_string(&stats).context(workflow_error::Encode2)?);
        }
        Operation::Repair {
            input,
            diagnostics,
            source_run,
            source_attempt,
            claim_retry,
            auth,
        } => {
            repair::confirm(
                session,
                &input,
                &diagnostics,
                source_run,
                source_attempt,
                claim_retry,
                auth,
            )
            .await
            .attach()?;
        }
        Operation::Retries { auth } => repair::retries(session, auth).await.attach()?,
        Operation::RepairRecovered { auth } => repair::recovered(session, auth).await.attach()?,
        Operation::Restore { input, round } => {
            let snapshot = restore(session, &input, round).await.attach()?;
            cli_result!(
                "{}",
                to_string(&snapshot.stats).context(workflow_error::Encode2)?
            );
        }
    }
    Ok(())
}

pub async fn run(operation: Operation, ctx: &Inputs, repo: Repository) -> Result<()> {
    let session = &Run::new(ctx, Some(repo), None).context(workflow_error::Artifact2)?;
    if !matches!(
        operation,
        Operation::Retries { .. } | Operation::RepairRecovered { .. }
    ) {
        session.key().context(workflow_error::Artifact2)?;
    }
    ctx.public_key().context(workflow_error::Cli2)?;
    let diagnostics = match &operation {
        Operation::Verify { diagnostics, .. } => diagnostics.clone(),
        _ => None,
    };
    if let Err(error) = execute(operation, session).await.attach() {
        if let Some(path) = diagnostics {
            let body = to_vec(&Diagnostic::from_error(&error)).context(workflow_error::Encode2)?;
            if let Err(source) = seal_diagnostic(session, &path, &body).attach() {
                return Err(source.context(workflow_error::DiagnosticWrite2 {
                    failure: Box::new(error),
                }));
            }
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordinary_failure_is_never_archive_evidence() {
        let bytes = to_vec(&Diagnostic::from_error(&workflow_error::Window2.build())).unwrap();
        assert!(matches!(
            from_slice::<Diagnostic>(&bytes),
            Ok(Diagnostic::Failure {
                category: Failure::Window,
                ..
            })
        ));
        assert!(from_slice::<Evidence>(&bytes).is_err());
    }
}
