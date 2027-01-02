//! 冻结后的验收来源是经过附件认证、原生产清单摘要和逐路径签名核对的原始回执。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    marker::PhantomData,
    path::{Path, PathBuf},
    result,
    time::Instant,
};

use error2::prelude::*;
use nixcache_core::{ContentFingerprint, PublicKey, cli_result};

#[cfg(feature = "test-ghcr")]
use crate::fixtures;
use crate::workflow::workflow_error;

pub(crate) mod archives;
pub(crate) mod cache;
mod checks;
mod delivery;
pub(crate) mod repair;
use clap::{Subcommand, ValueEnum};
#[cfg(test)]
use nixcache_core::json::from_slice;
use nixcache_core::{
    BuildRound, ExpiresAt, FrozenAt, NarInfo, Repository, RunAttempt, RunId, SnapshotId, StoreHash,
    SystemArch,
};
use nixcache_ghcr::roles::{ReadOnly, Repair};
use serde::{Deserialize, Serialize};
use serde_json::{to_string, to_vec};
use time::UtcDateTime;
use zeroize::Zeroizing;

use self::{
    archives::{Downloads, Selection},
    checks::{Identity, Inspection, ManagedArchive},
};
use crate::{
    artifact::{Purpose, Run, open_round, seal_diagnostic},
    github,
    init::check_private_package,
    inputs::Inputs,
    options::AuthTokenArgs,
    production::{Prepared, Production, PublishedSelection},
    receipt::{Submission, check_content, check_entry, content, official_signature},
    registry::Access,
    report::Basis,
    round::{SnapshotInput, restore_snapshot},
    workflow::WorkflowError,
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
        /// CI 摘要只输出准许公开的数值和故障类别
        #[arg(long)]
        summary: Option<PathBuf>,
        /// 仅有明确缺失或内容冲突时交付原密文供独立复核
        #[arg(long, requires = "diagnostics")]
        repair_directory: Option<PathBuf>,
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
    /// 核对原始加密材料，逐项领取，并只交付领取成功的调度参数
    ClaimRetries {
        #[arg(long)]
        candidates: PathBuf,
        #[arg(long)]
        result_file: PathBuf,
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
    /// 下载当前运行中指定轮次的原始快照
    Download {
        #[arg(long)]
        round: BuildRound,
        #[arg(long)]
        output_directory: PathBuf,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 只读核对原始附件和首次冻结时间，输出可公开的验收范围
    Restore {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: BuildRound,
        #[command(flatten)]
        output: RestoreOutput,
    },
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Full,
    Incremental,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Stats {
    expires_at: ExpiresAt,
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

pub use checks::Evidence;
pub use repair::RepairFailures;

use crate::workflow::{Causes, Failure};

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
                evidence: evidence.as_ref().clone(),
                recovery: Some(RecoveryDetail {
                    category: Failure::classify(source),
                    causes: Causes::capture(source),
                }),
            };
        }
        Self::Failure {
            category: Failure::classify(error),
            causes: Causes::capture(error),
        }
    }
}

/// 各平台的实际工作始终保留在回执中。验收和恢复只使用生产清单选中的归档。
struct Acceptance {
    submissions: Vec<Submission>,
    prepared: Prepared,
}

pub(crate) struct SnapshotFields {
    pub key: PublicKey,
    pub prepared: Prepared,
    pub level: Level,
    pub expires_at: ExpiresAt,
    pub official: BTreeMap<StoreHash, String>,
    pub repo: Repository,
    pub run: RunId,
    pub attempt: BuildRound,
    pub expected: usize,
    pub failed: bool,
    pub submissions: Vec<Submission>,
    pub snapshot_digest: SnapshotId,
}

pub(crate) struct Current;
struct Historical;

#[must_use]
pub(crate) struct Snapshot<State = Current> {
    state: PhantomData<State>,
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
        let now = UtcDateTime::now();
        // 仅回环测试可快进验收时钟，不能倒退或更改实际冻结时刻。
        #[cfg(feature = "test-ghcr")]
        let now = match fixtures::get().test_verify_at {
            Some(at) => {
                now.max(UtcDateTime::from_unix_timestamp(at).context(workflow_error::Time2)?)
            }
            None => now,
        };
        if now >= input.fields().expires_at.utc() {
            return workflow_error::Window2.fail();
        }
        Self::at_freeze(input).attach()
    }
}

// 历史分支只投影统计所需的数据，不交付可用于提交、修复或复验的对象。
pub(crate) fn history(input: SnapshotInput) -> Result<Basis> {
    let publisher = input.publisher();
    let frozen = Snapshot::<Historical>::at_freeze(input).attach()?;
    Basis::from_frozen(
        &frozen.acceptance.submissions,
        publisher,
        frozen.stats.complete,
        frozen.stats.level,
    )
    .attach()
}

impl<State> Snapshot<State> {
    fn at_freeze(input: SnapshotInput) -> Result<Self> {
        let SnapshotFields {
            key,
            prepared,
            level,
            expires_at,
            official: official_bodies,
            repo,
            run,
            attempt,
            expected,
            failed,
            submissions,
            snapshot_digest,
        } = input.into_fields();
        let frozen_at = prepared.frozen_at();
        let start = frozen_at.utc();
        if UtcDateTime::now() < start
            || start >= expires_at.utc()
            || submissions.iter().any(|s| expires_at > s.expires_at)
        {
            return workflow_error::Window2.fail();
        }
        let entries = prepared.selected();
        let mut selection = Selection::default();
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
            if !probes.insert(capture.probe.clone()) {
                return workflow_error::DuplicateProbe2.fail();
            }
            // 加密原件保留各平台实际上传结果，验收只使用统一提交选中的路径和归档。
            for item in &capture.paths {
                let hash = item.path.hash().clone();
                let message = content(item);
                check_content(&mut incoming, &message).context(workflow_error::Builder2)?;
                if let Some(entry) = entries.get(&hash) {
                    let signed = check_entry(entry, &message, &key, submission.receipt.system)
                        .context(workflow_error::Builder2)?;
                    selection
                        .include_archive(&signed)
                        .context(workflow_error::Builder2)?;
                    let archive = ManagedArchive::try_from(signed).attach()?;
                    archives.insert(hash.clone(), archive);
                } else if capture.private.contains_key(&hash) {
                    return workflow_error::MissingPrivate2.fail();
                }
            }
        }
        if entries.keys().any(|hash| !incoming.contains_key(hash)) {
            return workflow_error::Scope2.fail();
        }
        for submission in &submissions {
            selection
                .include(submission, entries)
                .context(workflow_error::Builder2)?;
        }
        let full = level == Level::Full;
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
            let message = ContentFingerprint::new(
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
        let stats = Stats {
            expires_at,
            level,
            round: attempt,
            frozen_at,
            attempts,
            platforms: submissions.len(),
            partial_platforms: partial,
            failed,
            peak_bytes,
            archives: downloads.count().attach()?,
            private_paths: entries.len(),
            changed: changed.len(),
            private_count: selection.archive_count(),
            dependency_only,
            complete: !failed && partial == 0 && submissions.len() == expected,
            timing: Timing::default(),
            faults: None,
        };
        Ok(Self {
            state: PhantomData,
            key,
            full,
            downloads,
            archives,
            identity: Identity::new(
                repo,
                run,
                attempt,
                snapshot_digest,
                frozen_at,
                expires_at,
                level,
            ),
            acceptance: Acceptance {
                submissions,
                prepared,
            },
            official,
            stats,
        })
    }
}

impl Snapshot {
    pub(crate) fn published<'a>(
        &self,
        published: &'a Production,
    ) -> Result<PublishedSelection<'a>> {
        let prepared = self.prepared();
        let matched = prepared
            .published(published)
            .context(workflow_error::Builder2)?;
        for submission in self.submissions() {
            for item in &submission.capture.paths {
                let hash = item.path.hash().clone();
                if published.is_isolated(&hash)
                    || published.entries.get(&hash).map(|entry| entry.entry())
                        != prepared.selected().get(&hash)
                {
                    return workflow_error::PublishedEntry2.fail();
                }
            }
        }
        Ok(matched)
    }

    async fn verify(&mut self, oci: ReadOnly, start: Instant) -> Result<()> {
        check_private_package(&oci)
            .await
            .context(workflow_error::Builder2)?;
        // 即使生产标签已切换，也只读取首次冻结的生产清单，核实全部分片、账本及捕获路径。
        let published = Production::load(&oci, &self.key, Some(self.prepared().digest()))
            .await
            .context(workflow_error::Builder2)?;
        let matched = self.published(&published).attach()?;
        self.stats.timing.snapshot_ms = start.elapsed().as_millis();
        let head = Instant::now();
        let mut inspection = Inspection::inspect(
            self.identity.clone(),
            &oci,
            matched.key(),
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
        let bytes = std::mem::take(&mut self.downloads)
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
            std::mem::take(&mut self.official),
            oci,
            &mut self.stats,
            |digest, failure| inspection.blob_error(digest, failure),
        )
        .await
        .attach();
        match (inspection.ensure_clean(&mut self.stats), result) {
            (Ok(()), Ok(())) => Ok(()),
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

#[derive(clap::Args, Debug)]
pub struct RestoreOutput {
    #[arg(long, requires = "receipt_attempts")]
    github_output: Option<PathBuf>,
    #[arg(long)]
    summary: Option<PathBuf>,
}
impl RestoreOutput {
    fn write(self, stats: &Stats, inputs: &Inputs) -> Result<()> {
        use std::{fs::OpenOptions, io::Write};

        use nixcache_core::json::from_str;
        if let Some(raw) = &inputs.receipt_attempts {
            let sources: BTreeMap<SystemArch, RunAttempt> =
                from_str(raw).context(workflow_error::Decode2)?;
            if stats.attempts.is_empty()
                || stats
                    .attempts
                    .iter()
                    .any(|(system, attempt)| sources.get(system) != Some(attempt))
            {
                return workflow_error::SourceSelection2.fail();
            }
        }
        if let Some(path) = self.github_output {
            let mut out = OpenOptions::new()
                .append(true)
                .open(path)
                .context(workflow_error::Io2)?;
            let level = match stats.level {
                Level::Full => "full",
                Level::Incremental => "incremental",
            };
            let systems = stats
                .attempts
                .keys()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let attempts = to_string(&stats.attempts).context(workflow_error::Encode2)?;
            writeln!(out,"round={}\nlevel={level}\nsystems={systems}\nattempts={attempts}\nfailed={}\ncomplete={}\nfrozen-at={}",stats.round,stats.failed,stats.complete,stats.frozen_at.utc().unix_timestamp()).context(workflow_error::Io2)?;
        }
        if let Some(path) = self.summary {
            let mut out = OpenOptions::new()
                .append(true)
                .create(true)
                .open(path)
                .context(workflow_error::Io2)?;
            let text = if stats.complete {
                "已覆盖全部预期平台。"
            } else {
                "只验收已提交范围，整轮保持失败。"
            };
            writeln!(
                out,
                "### 统一发布\n\n已提交平台数为 {}。{text}",
                stats.platforms
            )
            .context(workflow_error::Io2)?;
        }
        Ok(())
    }
}

pub(crate) enum Job {
    Verify {
        oci: ReadOnly,
        input: PathBuf,
        round: BuildRound,
        diagnostics: Option<PathBuf>,
        summary: Option<PathBuf>,
        repair_directory: Option<PathBuf>,
    },
    Repair {
        oci: Access<Repair>,
        input: PathBuf,
        diagnostics: PathBuf,
        source_run: RunId,
        source_attempt: RunAttempt,
        claim_retry: bool,
    },
    ClaimRetries {
        oci: Access<Repair>,
        token: Zeroizing<String>,
        candidates: PathBuf,
        result_file: PathBuf,
    },
    Download {
        round: BuildRound,
        token: Zeroizing<String>,
        output_directory: PathBuf,
    },
    Retries(ReadOnly),
    RepairRecovered(Access<Repair>),
    Restore {
        input: PathBuf,
        round: BuildRound,
        output: RestoreOutput,
    },
}

async fn execute(operation: Job, session: &Run<'_>) -> Result<()> {
    match operation {
        Job::Verify {
            input,
            round,
            oci,
            summary,
            ..
        } => {
            let start = Instant::now();
            let mut snapshot = restore(session, &input, round).await.attach()?;
            let cleanup =
                delivery::prepare(&snapshot.stats, session.inputs, &input, summary.is_some())
                    .attach()?;
            let result = snapshot.verify(oci, start).await.attach();
            if let Some(path) = summary
                && (result.is_ok() || snapshot.stats.faults.is_some())
            {
                delivery::report(&path, &snapshot.stats, cleanup, start.elapsed());
            }
            result?;
            cli_result!(
                "{}",
                to_string(&snapshot.stats).context(workflow_error::Encode2)?
            );
        }
        Job::Repair {
            input,
            diagnostics,
            source_run,
            source_attempt,
            claim_retry,
            oci,
        } => {
            repair::confirm(
                session,
                &input,
                &diagnostics,
                source_run,
                source_attempt,
                if claim_retry {
                    repair::Mode::Claim(None)
                } else {
                    repair::Mode::Repair
                },
                &oci,
            )
            .await
            .attach()?;
        }
        Job::ClaimRetries {
            oci,
            token,
            candidates,
            result_file,
        } => github::claim(session, &oci, &token, &candidates, &result_file)
            .await
            .attach()?,
        Job::Download {
            round,
            token,
            output_directory,
        } => github::snapshot(session, round, &token, &output_directory).attach()?,
        Job::Retries(oci) => repair::retries(session, oci).await.attach()?,
        Job::RepairRecovered(oci) => repair::recovered(session, oci).await.attach()?,
        Job::Restore {
            input,
            round,
            output,
        } => {
            let snapshot = restore(session, &input, round).await.attach()?;
            output.write(&snapshot.stats, session.inputs).attach()?;
            cli_result!(
                "{}",
                to_string(&snapshot.stats).context(workflow_error::Encode2)?
            );
        }
    }
    Ok(())
}

pub(crate) async fn run(operation: Job, ctx: &Inputs, repo: Repository) -> Result<()> {
    let session = &Run::new(ctx, Some(repo), None).context(workflow_error::Artifact2)?;
    if !matches!(
        operation,
        Job::Download { .. } | Job::Retries(_) | Job::RepairRecovered(_)
    ) {
        session.key().context(workflow_error::Artifact2)?;
    }
    ctx.public_key().context(workflow_error::Cli2)?;
    let diagnostics = match &operation {
        Job::Verify {
            diagnostics,
            repair_directory,
            input,
            ..
        } => diagnostics
            .clone()
            .map(|path| (path, repair_directory.clone(), input.clone())),
        _ => None,
    };
    if let Err(error) = execute(operation, session).await.attach() {
        if let Some((path, repair, input)) = diagnostics {
            let diagnostic = Diagnostic::from_error(&error);
            let body = to_vec(&diagnostic).context(workflow_error::Encode2)?;
            if let Err(source) = seal_diagnostic(session, &path, &body).attach() {
                return Err(source.context(workflow_error::DiagnosticWrite2 {
                    failure: Box::new(error),
                }));
            }
            if let Some(dir) = repair
                && matches!(&diagnostic,Diagnostic::Archives{evidence,..} if evidence.repairable())
                && let Err(source) = delivery::handoff(&dir, &input, &path).attach()
            {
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
