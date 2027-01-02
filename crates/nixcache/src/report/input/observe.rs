//! 原快照只能投影出历史事实。发布凭证和观测独立交付，均不能恢复任何操作权限。
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder},
    io::ErrorKind,
    num::NonZeroU64,
    ops::Deref,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    result,
};

use clap::Args;
use error2::prelude::*;
use nixcache_core::{
    BuildRound, FrozenAt, NarDigest, Repository, RunAttempt, RunId, SnapshotId, StoreHash,
    cli_result, diagnostic,
    json::{from_slice, from_str},
    public_warning,
};
use nixcache_ghcr::ContentDigest;
use serde::{Deserialize, Serialize};
use serde_json::to_vec;
use tempfile::{tempdir, tempdir_in};
use time::UtcDateTime;

use super::{
    BaselineHash, InputHash, PathRecord, Paths as PathsForReport, Performance, PlatformRecord,
    ReportError, Role, SamplePurpose, SampleReport, Source, System, Timing, report_error,
};
use crate::{
    artifact::{Purpose, Run, deliver_as, open_attempt, open_for},
    diagnostic::render as detail,
    github::{self, github_error},
    inputs::Inputs,
    options::AuthTokenArgs,
    receipt::Submission,
    report::{Counts, Rates, Record, percent},
    round::{SnapshotInput, observation_basis},
    snapshot::Level,
    stage::append,
    workflow::{WorkflowError, workflow_error},
};

type Result<T> = result::Result<T, WorkflowError>;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Origin {
    pub(super) attempt: RunAttempt,
    digest: ContentDigest,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct ScopeFields {
    pub(in crate::report) target: Repository,
    pub(super) run: RunId,
    pub(in crate::report) round: BuildRound,
    snapshot: SnapshotId,
    pub(in crate::report) frozen_at: FrozenAt,
    pub(super) sources: BTreeMap<System, Origin>,
}

/// 仅接收原构建轮次实际参与发布的回执，报告重跑不改变来源。
#[must_use]
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub(crate) struct Scope(ScopeFields);

impl Deref for Scope {
    type Target = ScopeFields;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Scope {
    pub(crate) fn from_frozen(input: &SnapshotInput) -> Self {
        let fields = input.fields();
        Self(ScopeFields {
            target: fields.repo.clone(),
            run: fields.run,
            round: fields.attempt,
            snapshot: fields.snapshot_digest.clone(),
            frozen_at: fields.prepared.frozen_at(),
            sources: input
                .sources()
                .iter()
                .map(|(&system, (attempt, digest))| {
                    (
                        system,
                        Origin {
                            attempt: *attempt,
                            digest: digest.clone(),
                        },
                    )
                })
                .collect(),
        })
    }
}

impl ScopeFields {
    pub(super) fn bind(
        self,
        run: RunId,
        delivery: RunAttempt,
    ) -> result::Result<Scope, ReportError> {
        let original = self.round.originating_attempt();
        if self.run != run
            || original > delivery
            || self.frozen_at.utc() > UtcDateTime::now()
            || self.sources.values().map(|s| s.attempt).max() != Some(original)
        {
            return report_error::Scope2.fail();
        }
        Ok(Scope(self))
    }
}

struct ExpectedPath {
    role: Role,
    bytes: NonZeroU64,
    refs: Vec<StoreHash>,
    archive: Option<NarDigest>,
    stored: Option<NonZeroU64>,
}
struct Expected {
    input: Option<InputHash>,
    paths: BTreeMap<StoreHash, ExpectedPath>,
}
#[must_use]
pub(crate) struct Basis {
    platforms: BTreeMap<System, Expected>,
    publisher: RunAttempt,
    complete: bool,
    level: Level,
}

impl Basis {
    pub(crate) fn published(&self, full: bool) -> bool {
        self.complete && (!full || self.level == Level::Full)
    }

    pub(crate) fn from_frozen(
        submissions: &[Submission],
        publisher: RunAttempt,
        complete: bool,
        level: Level,
    ) -> Result<Self> {
        let mut expected = BTreeMap::new();
        for sub in submissions {
            let capture = &sub.capture;
            let runtime = capture.runtime.iter().collect::<BTreeSet<_>>();
            let input = capture
                .input
                .as_ref()
                .map(|s| InputHash::from_bytes(s.as_str().as_bytes()));
            let mut paths = BTreeMap::new();
            for item in &capture.paths {
                let role = if capture.probe.as_ref() == Some(&item.path) {
                    Role::Probe
                } else if runtime.contains(&item.path) {
                    Role::Runtime
                } else {
                    Role::Build
                };
                let refs = item.references.iter().map(|p| p.hash().clone()).collect();
                let candidate = capture.private.get(item.path.hash());
                let archive = candidate.map(|c| c.entry.nar_digest.clone());
                let stored = candidate.and_then(|c| c.entry.narinfo_meta.file_size);
                if paths
                    .insert(
                        item.path.hash().clone(),
                        ExpectedPath {
                            role,
                            bytes: item.nar_size,
                            refs,
                            archive,
                            stored,
                        },
                    )
                    .is_some()
                {
                    return report_error::Sample2
                        .fail()
                        .context(workflow_error::Report2);
                }
            }
            if expected
                .insert(sub.receipt.system, Expected { input, paths })
                .is_some()
            {
                return workflow_error::DuplicatePlatform2.fail();
            }
        }
        Ok(Self {
            platforms: expected,
            publisher,
            complete,
            level,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Sample {
    system: System,
    receipt: ContentDigest,
    paths: Vec<PathRecord>,
    timing: Option<Timing>,
    performance: Option<Performance>,
    official_lookups: Option<Vec<StoreHash>>,
    sibling_candidates: Option<Vec<StoreHash>>,
}

fn platform(
    session: &Run<'_>,
    dir: &Path,
    system: System,
    origin: &Origin,
    expected: &Expected,
) -> Result<PlatformRecord> {
    let path = dir.join(format!("sample-{system}.enc"));
    let mut bytes = fs::read(path).context(workflow_error::Io2)?;
    let raw = open_for(
        session,
        &mut bytes,
        Purpose::Sample,
        origin.attempt,
        Some(system),
    )
    .context(workflow_error::Artifact2)?;
    let mut sample: Sample = from_slice(&raw).context(workflow_error::Decode2)?;
    let mut seen = BTreeSet::new();
    if sample.system != system
        || sample.receipt != origin.digest
        || sample
            .performance
            .as_ref()
            .is_some_and(|v| v.attempt != origin.attempt)
        || sample.paths.len() != expected.paths.len()
        || sample.paths.is_empty()
        || sample.paths.iter().any(|p| {
            !seen.insert(&p.id)
                || !expected.paths.get(&p.id).is_some_and(|e| {
                    e.role == p.role
                        && e.bytes == p.bytes
                        && e.refs == p.refs
                        && e.archive == p.archive
                        && e.stored == p.stored
                })
        })
        || sample
            .official_lookups
            .iter()
            .chain(&sample.sibling_candidates)
            .flatten()
            .any(|id| !expected.paths.contains_key(id))
    {
        return report_error::Sample2
            .fail()
            .context(workflow_error::Report2);
    }
    sample.paths.sort_by(|a, b| a.id.cmp(&b.id));
    let paths = PathsForReport::try_from(sample.paths).context(workflow_error::Report2)?;
    let baseline = if expected.input.is_some() && !paths.iter().any(|p| p.source == Source::Missing)
    {
        let items = paths
            .iter()
            .filter(|p| p.role != Role::Probe)
            .map(|p| (&p.id, p.covered, p.source == Source::Local))
            .collect::<Vec<_>>();
        Some(BaselineHash(InputHash::from_bytes(
            &to_vec(&items).context(workflow_error::Encode2)?,
        )))
    } else {
        None
    };
    Ok(PlatformRecord {
        system,
        paths: paths.into_records(),
        timing: sample.timing,
        attempt: origin.attempt,
        input: expected.input.clone(),
        baseline,
        performance: sample.performance,
    })
}

#[derive(Args, Debug)]
pub struct Proof {
    #[arg(long)]
    repo: Repository,
    #[arg(long)]
    round: BuildRound,
    #[arg(long)]
    input: PathBuf,
    #[arg(long)]
    output: PathBuf,
}

#[derive(Args, Debug)]
pub struct Observe {
    #[arg(long)]
    repo: Repository,
    #[arg(long)]
    round: BuildRound,
    #[arg(long)]
    purpose: SamplePurpose,
    #[arg(long)]
    output: PathBuf,
    #[command(flatten)]
    auth: AuthTokenArgs,
}
#[derive(Args, Debug)]
pub struct Backfill {
    #[arg(long)]
    repo: Repository,
    #[arg(long)]
    round: BuildRound,
    #[arg(long)]
    purpose: SamplePurpose,
    #[arg(long)]
    input_directory: PathBuf,
    #[arg(long)]
    archive_directory: PathBuf,
}
#[derive(Args, Debug)]
pub struct Render {
    #[arg(long)]
    summary: PathBuf,
    #[arg(long)]
    repo: Repository,
    #[arg(long)]
    input: PathBuf,
}

fn save(session: &Run<'_>, purpose: Purpose, path: &Path, data: &impl Serialize) -> Result<()> {
    let raw = to_vec(data).context(workflow_error::Encode2)?;
    deliver_as(session, purpose, path, &raw).context(workflow_error::Artifact2)
}

pub(crate) fn proof(args: Proof, ctx: &Inputs) -> Result<()> {
    let session = Run::new(ctx, Some(args.repo), None).context(workflow_error::Artifact2)?;
    let (scope, basis) = observation_basis(&session, &args.input, args.round).attach()?;
    if basis.publisher > session.attempt().context(workflow_error::Artifact2)? {
        return workflow_error::SourceSelection2.fail();
    }
    save(&session, Purpose::Publication, &args.output, &scope).attach()
}

fn collect(
    session: &Run<'_>,
    dir: &Path,
    scope: Scope,
    basis: Basis,
    purpose: SamplePurpose,
    token: Option<&str>,
) -> Result<SampleReport> {
    let mut platforms = Vec::new();
    let mut missing = Vec::new();
    for (&system, origin) in &scope.sources {
        let expected = basis
            .platforms
            .get(&system)
            .context(workflow_error::SourceSelection2)?;
        let read = || -> Result<PlatformRecord> {
            if let Some(token) = token {
                github::download_sample(session, token, system, origin.attempt, dir).attach()?;
            }
            platform(session, dir, system, origin, expected).attach()
        };
        match read() {
            Ok(p) => platforms.push(p),
            Err(e) => {
                diagnostic!("平台 {system} 观测缺失\n{}", detail(&e));
                public_warning!("::warning::平台 {system} 未取得与原回执匹配的观测，已排除该平台");
                missing.push(system);
            }
        }
    }
    Ok(SampleReport {
        scope,
        purpose,
        platforms,
        missing,
    })
}

pub(crate) fn observe(args: Observe, ctx: &Inputs) -> Result<()> {
    let session = Run::new(ctx, Some(args.repo), None).context(workflow_error::Artifact2)?;
    let token = args.auth.resolve_token().context(workflow_error::Cli2)?;
    let dir = tempdir().context(workflow_error::Io2)?;
    let dir = dir.path();
    github::snapshot(&session, args.round, &token, dir).attach()?;
    let (scope, basis) =
        observation_basis(&session, &dir.join("snapshot.enc"), args.round).attach()?;
    if let Some(raw) = &ctx.receipt_attempts {
        let expected: BTreeMap<System, RunAttempt> =
            from_str(raw).context(workflow_error::Decode2)?;
        if expected
            .iter()
            .ne(scope.sources.iter().map(|(s, o)| (s, &o.attempt)))
        {
            return workflow_error::SourceSelection2.fail();
        }
    }
    let data = collect(&session, dir, scope, basis, args.purpose, Some(&token)).attach()?;
    save(&session, Purpose::Observation, &args.output, &data).attach()
}

fn read_report(session: &Run<'_>, path: &Path) -> Result<SampleReport> {
    let attempt = session.attempt().context(workflow_error::Artifact2)?;
    let raw = open_attempt(session, path, Purpose::Observation, attempt)
        .context(workflow_error::Artifact2)?;
    from_slice::<SampleReport<ScopeFields>>(&raw)
        .context(workflow_error::Decode2)?
        .bind(session.id().context(workflow_error::Artifact2)?, attempt)
        .context(workflow_error::Report2)
}

#[must_use]
pub(crate) struct AuditScope {
    scope: Scope,
    delivery: RunAttempt,
}

impl AuditScope {
    pub(crate) fn original_round(session: &Run<'_>, path: &Path) -> Result<BuildRound> {
        let report = read_report(session, path).attach()?;
        Ok(report.scope.round)
    }

    pub(crate) fn read(session: &Run<'_>, file: &Path, delivery: RunAttempt) -> Result<Self> {
        let bytes = open_attempt(session, file, Purpose::Publication, delivery)
            .context(workflow_error::Artifact2)?;
        let scope = from_slice::<ScopeFields>(&bytes)
            .context(workflow_error::Decode2)?
            .bind(session.id().context(workflow_error::Artifact2)?, delivery)
            .context(workflow_error::Report2)?;
        if Some(&scope.target) != session.target.as_ref() {
            return workflow_error::SnapshotOrigin2.fail();
        }
        Ok(Self { scope, delivery })
    }

    pub(crate) fn round(&self) -> BuildRound {
        self.scope.round
    }

    pub(crate) fn platforms(&self) -> impl Iterator<Item = (System, RunAttempt)> + '_ {
        self.scope
            .sources
            .iter()
            .map(|(system, source)| (*system, source.attempt))
    }

    pub(crate) fn verify(
        self,
        session: &Run<'_>,
        dir: &Path,
        expected: &[System],
    ) -> Result<Basis> {
        let (scope, basis) =
            observation_basis(session, &dir.join("snapshot.enc"), self.scope.round).attach()?;
        if self.scope != scope
            || basis.publisher > self.delivery
            || expected.len() != scope.sources.len()
            || expected
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
                .iter()
                .ne(scope.sources.keys())
        {
            return workflow_error::SourceSelection2.fail();
        }
        Ok(basis)
    }
}

pub(crate) fn audit_observation(
    session: &Run<'_>,
    proof: AuditScope,
    dir: &Path,
    expected: &[System],
) -> Result<()> {
    let report: SampleReport = read_report(session, &dir.join("observation.enc")).attach()?;
    if report.scope != proof.scope {
        return workflow_error::SnapshotOrigin2.fail();
    }
    let basis = proof.verify(session, dir, expected).attach()?;
    if !basis.published(false) {
        return workflow_error::SourceSelection2.fail();
    }
    let data = collect(
        session,
        dir,
        report.scope.clone(),
        basis,
        report.purpose,
        None,
    )
    .attach()?;
    if report != data || !data.missing.is_empty() {
        return report_error::Sample2
            .fail()
            .context(workflow_error::Report2);
    }
    if data.platforms.iter().any(|p| {
        p.baseline.is_none()
            || p.input.is_none()
            || p.timing
                .as_ref()
                .is_none_or(|t| t.build_ms.is_none() || t.finish_ms.is_none())
            || p.performance
                .as_ref()
                .is_none_or(|perf| perf.status != Some(0))
    }) {
        return github_error::Missing2 {
            name: "平台样本的构建基线、状态或计时".to_owned(),
        }
        .fail()
        .context(workflow_error::Github2);
    }
    Ok(())
}

pub(crate) fn render(args: Render, ctx: &Inputs) -> Result<()> {
    let session = Run::new(ctx, Some(args.repo), None).context(workflow_error::Artifact2)?;
    let report: SampleReport = read_report(&session, &args.input).attach()?;
    if Some(&report.scope.target) != session.target.as_ref() {
        return workflow_error::SourceSelection2.fail();
    }
    let Record::Observation(report) = report.into_row().context(workflow_error::Report2)?.record
    else {
        return workflow_error::SourceSelection2.fail();
    };
    let mut table = String::from(
        "## 原发布快照的缓存复用\n\n| 平台 | 构建前私有覆盖 | 私有实际复用 | 全部缓存实际复用 | 来源未知 |\n|---|---:|---:|---:|---:|\n",
    );
    for p in report.platforms {
        if p.attempt != report.scope.round.originating_attempt() {
            table.push_str(&format!(
                "|{}|沿用原回执|不重复计入|不重复计入|—|\n",
                p.system
            ));
            continue;
        }
        let mut paths = Counts::default();
        let mut bytes = Counts::default();
        for item in p.paths.iter().filter(|p| p.role != Role::Probe) {
            paths.add(item, 1).context(workflow_error::Report2)?;
            bytes
                .add(item, u128::from(item.bytes.get()))
                .context(workflow_error::Report2)?;
        }
        let paths = Rates::try_from(paths).context(workflow_error::Report2)?;
        let bytes = Rates::try_from(bytes).context(workflow_error::Report2)?;
        let pair = |a, b| format!("{} / {}", percent(a), percent(b));
        let actual = |a, b| {
            if paths.counts.missing == 0 {
                pair(a, b)
            } else {
                "未知".to_owned()
            }
        };
        let unknown = if paths.counts.missing == 0 {
            paths.counts.unknown.to_string()
        } else {
            "未知".to_owned()
        };
        table.push_str(&format!(
            "|{}|{}|{}|{}|{}|\n",
            p.system,
            pair(paths.coverage, bytes.coverage),
            actual(paths.private, bytes.private),
            actual(paths.all, bytes.all),
            unknown
        ));
    }
    table.push_str("\n分别按路径数 / 未压缩 NAR 字节计算。排除独立探针。实际复用率仅统计新增路径，来源未知仍计入分母。\n");
    for system in report.missing {
        table.push_str(&format!("\n{system} 缺少已认证观测记录。\n"));
    }
    append(&args.summary, &table).context(workflow_error::Builder2)
}

fn private_dir(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path).context(workflow_error::Io2)?;
            if !meta.is_dir() || meta.permissions().mode() & 0o777 != 0o700 {
                return report_error::Archive2
                    .fail()
                    .context(workflow_error::Report2);
            }
            Ok(())
        }
        Err(e) => Err(e.context(workflow_error::Io2)),
    }
}

pub(crate) fn backfill(args: Backfill, ctx: &Inputs) -> Result<()> {
    let session = Run::new(ctx, Some(args.repo), None).context(workflow_error::Artifact2)?;
    let id = session.id().context(workflow_error::Artifact2)?;
    let attempt = session.attempt().context(workflow_error::Artifact2)?;
    let dir = &args.input_directory;
    let (scope, basis) =
        observation_basis(&session, &dir.join("snapshot.enc"), args.round).attach()?;
    if basis.publisher != attempt {
        return workflow_error::SourceSelection2.fail();
    }
    let report = collect(&session, dir, scope, basis, args.purpose, None).attach()?;
    let mut archive = args.archive_directory;
    if let Some(parent) = archive.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .context(workflow_error::Io2)?;
    }
    private_dir(&archive).attach()?;
    for part in session
        .repository()
        .context(workflow_error::Artifact2)?
        .split('/')
    {
        archive.push(part);
        private_dir(&archive).attach()?;
    }
    let path = archive.join(format!("{id}-{attempt}"));
    if path.try_exists().context(workflow_error::Io2)? {
        private_dir(&path).attach()?;
        for name in ["observation.enc", "publication.enc"] {
            super::archive_file(&path.join(name)).context(workflow_error::Report2)?;
        }
        let old = read_report(&session, &path.join("observation.enc")).attach()?;
        let proof = AuditScope::read(&session, &path.join("publication.enc"), attempt).attach()?;
        if old != report || proof.scope != report.scope {
            return report_error::Conflict2
                .fail()
                .context(workflow_error::Report2);
        }
    } else {
        let tmp = tempdir_in(&archive).context(workflow_error::Io2)?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))
            .context(workflow_error::Io2)?;
        save(
            &session,
            Purpose::Publication,
            &tmp.path().join("publication.enc"),
            &report.scope,
        )
        .attach()?;
        save(
            &session,
            Purpose::Observation,
            &tmp.path().join("observation.enc"),
            &report,
        )
        .attach()?;
        fs::rename(tmp.path(), &path).context(workflow_error::Io2)?;
    }
    cli_result!(
        "已认证发布快照，已补算 {} 个平台，缺失 {} 个平台",
        report.platforms.len(),
        report.missing.len()
    );
    Ok(())
}
