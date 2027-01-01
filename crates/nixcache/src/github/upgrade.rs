//! 本机只读升级验收。只查询 GitHub 的运行、作业、注解和原始附件，不创建写包或调度客户端。
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    num::NonZeroU64,
    path::Path,
};

use clap::{Args, ValueEnum};
use error2::prelude::*;
use nixcache_core::{JobId, Repository, RunAttempt, SystemArch, cli_result, diagnostic};
use serde::{Deserialize, Serialize};
use serde_json::to_string;
use tempfile::{TempDir, tempdir};
use zeroize::Zeroizing;

use super::{
    GithubError, Result, Run,
    ci::{File, Identity, Trust, build, read, systems},
    github_error,
    history::{Execution, Outcome, Reader, State, Task, Workflow},
    timing::{Jobs, Record, ReviewRecord},
    workflow_error,
};
use crate::{
    artifact::{DiagnosticScope, audit_diagnostic, open_metrics, write_new},
    diagnostic::render,
    error::builder_error,
    inputs::{Inputs, in_actions},
    metrics::{audit_journal, audit_sources},
    options::AuthTokenArgs,
    report::{AuditScope, audit_observation},
    workflow::{Failure, WorkflowError},
};

#[derive(Debug, Args)]
pub struct Upgrade {
    #[command(flatten)]
    auth: AuthTokenArgs,
    #[command(flatten)]
    trust: Trust,
    #[command(flatten)]
    jobs: Jobs,
    #[arg(long)]
    repo: Repository,
    #[arg(long, value_delimiter = ',', required = true)]
    checks: Vec<Check>,
    #[arg(long)]
    review_workflow: Option<Workflow>,
    #[arg(long)]
    timing_workflow: Option<Workflow>,
    /// 已知重试、降级或失败时应当交付的诊断附件名。按本次尝试核实所有密文。
    #[arg(long)]
    required_diagnostic: Vec<String>,
}
#[derive(Clone, Copy, Debug, Serialize, ValueEnum, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "kebab-case")]
enum Check {
    Build,
    Publication,
    FullVerification,
    Steps,
    Annotations,
    Uploads,
    Observation,
    Stages,
    Timing,
    Review,
    Diagnostics,
}
#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "kebab-case")]
enum Status {
    Passed,
    Insufficient,
    Failed,
}
// 只交付编号、平台和稳定的失败分类。作业名、步骤文案、注解和外部原文不写入结果。
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum Reason {
    MissingJob,
    DuplicateJob,
    CopiedJob,
    MissingExecution,
    Pending,
    Job {
        outcome: Outcome,
    },
    MissingSteps,
    Step {
        position: usize,
        outcome: Option<Outcome>,
    },
    Annotations {
        count: usize,
    },
    Operation {
        category: Failure,
    },
    Diagnostic {
        attempt: RunAttempt,
        category: Failure,
    },
}
#[derive(Serialize)]
struct Issue {
    job: Option<NonZeroU64>,
    system: Option<SystemArch>,
    status: Status,
    reason: Reason,
}
#[derive(Serialize)]
struct Item {
    check: Check,
    status: Status,
    issues: Vec<Issue>,
}
impl Item {
    fn new(check: Check) -> Self {
        Self {
            check,
            status: Status::Passed,
            issues: Vec::new(),
        }
    }
    fn issue(
        &mut self,
        job: Option<NonZeroU64>,
        system: Option<SystemArch>,
        status: Status,
        reason: Reason,
    ) {
        self.status = self.status.max(status);
        self.issues.push(Issue {
            job,
            system,
            status,
            reason,
        });
    }
    fn error(
        &mut self,
        job: Option<NonZeroU64>,
        system: Option<SystemArch>,
        error: &WorkflowError,
    ) {
        diagnostic!(
            "核查 {:?}，作业 {:?}，平台 {:?}，{}",
            self.check,
            job,
            system,
            render(error)
        );
        self.issue(
            job,
            system,
            status(error),
            Reason::Operation {
                category: Failure::classify(error),
            },
        );
    }
    fn outcome(&mut self, job: &Task, system: Option<SystemArch>) {
        if job.status != State::Completed || job.conclusion.is_none() {
            self.issue(Some(job.id), system, Status::Insufficient, Reason::Pending);
        }
        if let Some(outcome) = job.conclusion
            && outcome != Outcome::Success
        {
            self.issue(
                Some(job.id),
                system,
                Status::Failed,
                Reason::Job { outcome },
            );
        }
    }
    fn steps(&mut self, job: &Task) {
        let steps = job.steps.as_deref().unwrap_or_default();
        if steps.is_empty() {
            self.issue(
                Some(job.id),
                None,
                Status::Insufficient,
                Reason::MissingSteps,
            );
        }
        for (index, step) in steps.iter().enumerate() {
            let status = match step.conclusion {
                Some(Outcome::Success | Outcome::Skipped) => continue,
                Some(
                    Outcome::Failure | Outcome::Cancelled | Outcome::TimedOut | Outcome::Unknown,
                ) => Status::Failed,
                None => Status::Insufficient,
            };
            self.issue(
                Some(job.id),
                None,
                status,
                Reason::Step {
                    position: index.saturating_add(1),
                    outcome: step.conclusion,
                },
            );
        }
    }
}
#[derive(Serialize)]
struct Audit {
    source: Identity,
    status: Status,
    checks: Vec<Item>,
}
#[derive(Deserialize)]
struct UploadReport {
    uploads: Uploads,
}
#[derive(Deserialize)]
struct Uploads {
    complete: bool,
    bytes: u128,
    sources: Vec<Measurement>,
}
#[derive(Deserialize)]
struct Measurement {
    key: String,
    bytes: u128,
    complete: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stage {
    attempt: RunAttempt,
    success: bool,
    started_at_ms: Option<u64>,
    finished_at_ms: u64,
    elapsed_ms: Option<u64>,
    round_ms: Option<u64>,
}
struct Data<'a> {
    api: Reader<'a>,
    source: Identity,
    run: Execution,
    jobs: Vec<Task>,
    systems: Vec<SystemArch>,
    session: Run<'a>,
}
fn verdict(pass: bool) -> Result<()> {
    if !pass {
        return github_error::Evidence2
            .fail()
            .context(workflow_error::Github2);
    }
    Ok(())
}
fn missing(name: String) -> WorkflowError {
    github_error::Missing2 { name }
        .build()
        .context(workflow_error::Github2)
}
fn status(error: &WorkflowError) -> Status {
    match error {
        WorkflowError::Github { source } => match source {
            GithubError::Missing { .. }
            | GithubError::Timing { .. }
            | GithubError::IncompleteHistory { .. }
            | GithubError::UncertainPublication { .. }
            | GithubError::Incomplete { .. }
            | GithubError::Exit { .. } => Status::Insufficient,
            GithubError::WorkflowDefinition { .. }
            | GithubError::Source { .. }
            | GithubError::Inputs { .. }
            | GithubError::Mapping { .. }
            | GithubError::Origin { .. }
            | GithubError::Evidence { .. }
            | GithubError::Duplicate { .. }
            | GithubError::Job { .. } => Status::Failed,
        },
        WorkflowError::Io { .. }
        | WorkflowError::MissingPlatforms { .. }
        | WorkflowError::MissingSources { .. }
        | WorkflowError::MissingSize { .. }
        | WorkflowError::MissingInput { .. }
        | WorkflowError::MissingProbe { .. }
        | WorkflowError::NoReceipts { .. }
        | WorkflowError::NoAttempt { .. }
        | WorkflowError::UnconfirmedCommit { .. }
        | WorkflowError::MissingPrivate { .. }
        | WorkflowError::MissingPathManifest { .. }
        | WorkflowError::MissingPath { .. }
        | WorkflowError::Uncertain { .. }
        | WorkflowError::MissingArchive { .. }
        | WorkflowError::Interrupted { .. } => Status::Insufficient,
        WorkflowError::Report { .. }
        | WorkflowError::StatisticsOverflow { .. }
        | WorkflowError::NarInfo { .. }
        | WorkflowError::Archives { .. }
        | WorkflowError::ArchiveRecovery { .. }
        | WorkflowError::Recovery { .. }
        | WorkflowError::NotRepairable { .. }
        | WorkflowError::DiagnosticWrite { .. }
        | WorkflowError::Builder { .. }
        | WorkflowError::Cli { .. }
        | WorkflowError::Oci { .. }
        | WorkflowError::Artifact { .. }
        | WorkflowError::Decode { .. }
        | WorkflowError::Encode { .. }
        | WorkflowError::Time { .. }
        | WorkflowError::Core { .. }
        | WorkflowError::Value { .. }
        | WorkflowError::Official { .. }
        | WorkflowError::DuplicatePlatform { .. }
        | WorkflowError::SourceSelection { .. }
        | WorkflowError::Receipt { .. }
        | WorkflowError::EmptyInput { .. }
        | WorkflowError::PublicationConflict { .. }
        | WorkflowError::DuplicateProbe { .. }
        | WorkflowError::OfficialProof { .. }
        | WorkflowError::Environment { .. }
        | WorkflowError::PlanIdentity { .. }
        | WorkflowError::CommitAndRead { .. }
        | WorkflowError::CommitContent { .. }
        | WorkflowError::Window { .. }
        | WorkflowError::SnapshotOrigin { .. }
        | WorkflowError::ReceiptDigest { .. }
        | WorkflowError::VerificationProbe { .. }
        | WorkflowError::Scope { .. }
        | WorkflowError::OfficialScope { .. }
        | WorkflowError::OfficialSignature { .. }
        | WorkflowError::SnapshotIdentity { .. }
        | WorkflowError::SpaceOverflow { .. }
        | WorkflowError::InsufficientSpace { .. }
        | WorkflowError::PublishedEntry { .. }
        | WorkflowError::DiagnosticOrigin { .. }
        | WorkflowError::DiagnosticScope { .. }
        | WorkflowError::FaultIdentity { .. }
        | WorkflowError::ProductionChanged { .. }
        | WorkflowError::OfficialOrigin { .. }
        | WorkflowError::OfficialArchive { .. } => Status::Failed,
    }
}
fn bytes(path: &Path) -> Result<Vec<u8>> {
    if !fs::symlink_metadata(path)
        .context(workflow_error::Io2)?
        .is_file()
    {
        return github_error::Origin2
            .fail()
            .context(workflow_error::Github2);
    }
    fs::read(path).context(workflow_error::Io2)
}

impl Data<'_> {
    fn download(&self, files: &[File], name: &str) -> Result<TempDir> {
        if !files.iter().any(|f| f.name == name && f.available()) {
            return Err(missing(name.to_owned()));
        }
        self.api.download(self.source.run, name).attach()
    }

    fn evidence_file(&self, files: &[File], root: &Path, name: &str, file: &str) -> Result<()> {
        let dir = self.download(files, name).attach()?;
        let data = bytes(&dir.path().join(file)).attach()?;
        write_new(&root.join(file), &data).context(workflow_error::Artifact2)
    }
    fn proof(&self, files: &[File], root: &Path, attempt: RunAttempt) -> Result<AuditScope> {
        let dir = self
            .download(files, &format!("nixcache-publication-attempt-{attempt}"))
            .attach()?;
        let proof = AuditScope::read(&self.session, &dir.path().join("publication.enc"), attempt)
            .attach()?;
        self.evidence_file(
            files,
            root,
            &format!("nixcache-snapshot-attempt-{}", proof.round()),
            "snapshot.enc",
        )
        .attach()?;
        Ok(proof)
    }
    fn publication(&self, full: bool) -> Result<()> {
        let files = self.api.files(&self.run).attach()?;
        let root = tempdir().context(workflow_error::Io2)?;
        let proof = self
            .proof(&files, root.path(), self.source.attempt)
            .attach()?;
        let basis = proof
            .verify(&self.session, root.path(), &self.systems)
            .attach()?;
        verdict(basis.published(full)).attach()
    }
    fn observation(&self, files: &[File]) -> Result<()> {
        let n = self.source.attempt;
        let root = tempdir().context(workflow_error::Io2)?;
        let dir = root.path();
        self.evidence_file(
            files,
            dir,
            &format!("nixcache-observation-attempt-{n}"),
            "observation.enc",
        )
        .attach()?;
        let original =
            AuditScope::original_round(&self.session, &dir.join("observation.enc")).attach()?;
        let mut published = None;
        // 报告可以晚于发布。只接受同一轮已认证的凭证，不借用别的轮次。
        for number in (original.originating_attempt().get()..=n.get()).rev() {
            let attempt = RunAttempt::try_from(number).context(workflow_error::Value2)?;
            let name = format!("nixcache-publication-attempt-{attempt}");
            if !files.iter().any(|f| f.available() && f.name == name) {
                continue;
            }
            let proof = self.proof(files, dir, attempt).attach()?;
            if proof.round() != original {
                return workflow_error::SnapshotOrigin2.fail();
            }
            published = Some(proof);
            break;
        }
        let proof = published.ok_or_else(|| missing("发布凭证".to_owned()))?;
        for (system, source) in proof.platforms() {
            self.evidence_file(
                files,
                dir,
                &format!("nixcache-receipt-{system}-attempt-{source}"),
                &format!("sample-{system}.enc"),
            )
            .attach()?;
        }
        audit_observation(&self.session, proof, dir, &self.systems).attach()
    }

    fn uploads(&self, jobs: &Jobs, files: &[File]) -> Result<()> {
        let n = self.source.attempt;
        let dir = self
            .download(files, &format!("nixcache-upload-report-attempt-{n}"))
            .attach()?;
        let report: UploadReport = read(&dir.path().join("upload-report.json")).attach()?;
        let expected = audit_sources(&self.jobs, &jobs.build_prefix, &jobs.publish_job, n)
            .context(builder_error::Metrics2)
            .context(workflow_error::Builder2)?;
        verdict(!expected.is_empty()).attach()?;
        let mut seen = BTreeSet::new();
        let mut total = 0u128;
        for row in report.uploads.sources {
            if !expected.contains(&row.key) || !seen.insert(row.key.clone()) {
                return workflow_error::SourceSelection2.fail();
            }
            let source = self.download(files, &row.key).attach()?;
            let mut raw = bytes(&source.path().join("metrics.enc")).attach()?;
            let body = open_metrics(&self.session, &row.key, &mut raw)
                .context(workflow_error::Artifact2)?;
            let count = audit_journal(body)
                .context(builder_error::Metrics2)
                .context(workflow_error::Builder2)?;
            verdict(row.complete && count == row.bytes).attach()?;
            total = total
                .checked_add(count)
                .context(workflow_error::StatisticsOverflow2)?;
        }
        verdict(report.uploads.complete && report.uploads.bytes == total && expected == seen)
            .attach()
    }

    fn stage(&self, files: &[File], key: &JobId, freeze: bool) -> Result<()> {
        let n = self.source.attempt;
        let (kind, file) = if freeze {
            ("freeze", "freeze")
        } else {
            ("verification", "verify")
        };
        let name = format!("nixcache-{kind}-attempt-{n}");
        let dir = self.download(files, &name).attach()?;
        let stage: Stage = read(&dir.path().join(format!("{file}-timing.json"))).attach()?;
        verdict(stage.attempt == n && stage.success).attach()?;
        let mut matches = self
            .jobs
            .iter()
            .filter(|job| job.run_attempt == n && job.matches(key));
        let job = matches.next().ok_or_else(|| missing(name.clone()))?;
        verdict(
            matches.next().is_none() && job.executed() && job.conclusion == Some(Outcome::Success),
        )
        .attach()?;
        let (Some(from), Some(to), Some(start), Some(elapsed)) = (
            job.started_at,
            job.completed_at,
            stage.started_at_ms,
            stage.elapsed_ms,
        ) else {
            return Err(missing(name));
        };
        let first = if freeze {
            let round = stage.round_ms.ok_or_else(|| missing(name))?;
            stage
                .finished_at_ms
                .checked_sub(round)
                .context(github_error::Evidence2)
                .context(workflow_error::Github2)?
        } else {
            start
        };
        // 接口只提供整秒的作业时间，计时记录保留毫秒。
        verdict(
            first <= start
                && stage.finished_at_ms.checked_sub(start) == Some(elapsed)
                && i128::from(first.div_euclid(1000)) >= i128::from(from.0.unix_timestamp())
                && i128::from(stage.finished_at_ms.div_euclid(1000))
                    <= i128::from(to.0.unix_timestamp()),
        )
        .attach()
    }
    fn stages(&self, jobs: &Jobs, files: &[File], item: &mut Item) -> Result<()> {
        let n = self.source.attempt;
        for (key, freeze) in [(&jobs.verify_job, false), (&jobs.publish_job, true)] {
            if let Err(error) = self.stage(files, key, freeze).attach() {
                let id = self
                    .jobs
                    .iter()
                    .find(|j| j.run_attempt == n && j.matches(key))
                    .map(|j| j.id);
                item.error(id, None, &error);
            }
        }
        let dir = self
            .download(files, &format!("nixcache-timing-attempt-{n}"))
            .attach()?;
        let record: Record = read(&dir.path().join("build-timing.json")).attach()?;
        verdict(
            record
                .matches_sample(&self.source, &self.run, &self.jobs, jobs, &self.systems)
                .attach()?,
        )
        .attach()
    }

    fn annotations(&self, job: &Task, item: &mut Item) {
        match self.api.annotations(job.id).attach() {
            Ok(notes) if notes.is_empty() => (),
            Ok(notes) => item.issue(
                Some(job.id),
                None,
                Status::Failed,
                Reason::Annotations { count: notes.len() },
            ),
            Err(error) => item.error(Some(job.id), None, &error),
        }
    }
    fn delivery_jobs(&self, run: &Execution, item: &mut Item) -> Result<()> {
        let jobs = self.api.jobs(run.id).attach()?;
        let mut executed = false;
        let mut attempts = BTreeSet::new();
        for job in &jobs {
            attempts.insert(job.run_attempt);
            if job.conclusion != Some(Outcome::Skipped) {
                item.outcome(job, None);
                item.steps(job);
                if job.runner_id.is_none_or(|n| n == 0)
                    || job.started_at.is_none()
                    || job.completed_at.is_none()
                {
                    item.issue(
                        Some(job.id),
                        None,
                        Status::Insufficient,
                        Reason::MissingExecution,
                    );
                } else if job.run_attempt == run.run_attempt
                    && !jobs
                        .iter()
                        .any(|prior| prior.name == job.name && job.copied_from(prior))
                {
                    executed = true;
                }
            }
            self.annotations(job, item);
        }
        if !executed
            || attempts
                .iter()
                .map(|n| n.get())
                .ne(1..=run.run_attempt.get())
        {
            item.issue(None, None, Status::Insufficient, Reason::MissingJob);
        }
        Ok(())
    }
    fn followup(&self, policy: &Upgrade, item: &mut Item, review: bool) -> Result<()> {
        let (kind, workflow) = if review {
            ("review", &policy.review_workflow)
        } else {
            ("elapsed", &policy.timing_workflow)
        };
        let workflow = workflow
            .as_ref()
            .context(github_error::Mapping2)
            .context(workflow_error::Github2)?;
        let name = format!(
            "nixcache-{kind}-{}-attempt-{}",
            self.source.run, self.source.attempt
        );
        let run = self.api.followup(&name).attach()?;
        if !run.trusted(workflow, &policy.trust.branch)
            || !run.event.is_workflow_run()
            || run.id == self.source.run
            || run.repository.id != self.run.repository.id
        {
            return github_error::Origin2
                .fail()
                .context(workflow_error::Github2);
        }
        if run.status != State::Completed {
            return Err(missing(name));
        }
        if let Err(error) = self.delivery_jobs(&run, item).attach() {
            item.error(None, None, &error);
        }
        let delivery = Identity {
            run: run.id,
            repository: self.source.repository.clone(),
            attempt: run.run_attempt,
        };
        let dir = self.api.download(run.id, &name).attach()?;
        if review {
            let record: ReviewRecord = read(&dir.path().join("review.json")).attach()?;
            verdict(
                record.source == self.source
                    && record.delivery == delivery
                    && record.result == Outcome::Success,
            )
            .attach()?;
        } else {
            let record: Record = read(&dir.path().join("completed-timing.json")).attach()?;
            let expected = policy
                .jobs
                .record(self.source.clone(), delivery, &self.run, &self.jobs, None)
                .attach()?;
            verdict(record == expected && record.complete(&self.systems)).attach()?;
        }
        verdict(run.conclusion == Some(Outcome::Success)).attach()
    }

    fn diagnostic(
        &self,
        files: &[File],
        name: &str,
        n: RunAttempt,
        system: Option<SystemArch>,
    ) -> Result<()> {
        let dir = self.download(files, name).attach()?;
        let build = system.is_some_and(|s| name == format!("diagnostic-{s}-attempt-{n}"));
        let mut found = false;
        for entry in fs::read_dir(dir.path()).context(workflow_error::Io2)? {
            let file = entry.context(workflow_error::Io2)?.path();
            if !file.extension().is_some_and(|ext| ext == "enc")
                || build && !file.ends_with("build-diagnostic.enc")
            {
                return workflow_error::DiagnosticOrigin2.fail();
            }
            let scope = match system {
                Some(s)
                    if build
                        && ["partial", "empty"].iter().any(|outcome| {
                            files.iter().any(|f| {
                                f.name == format!("nixcache-outcome-{s}-{outcome}-attempt-{n}")
                            })
                        }) =>
                {
                    DiagnosticScope::BuildFailure(s)
                }
                // 输入下载和回执上传计时由无平台的控制命令独立密封。
                Some(s)
                    if name == format!("nixcache-input-diagnostic-{s}-attempt-{n}")
                        && file.ends_with("input-diagnostic.enc") =>
                {
                    DiagnosticScope::Control
                }
                Some(s)
                    if name == format!("nixcache-capture-diagnostic-{s}-attempt-{n}")
                        && file.ends_with("receipt-stage-diagnostic.enc") =>
                {
                    DiagnosticScope::Control
                }
                Some(s) => DiagnosticScope::Platform(s),
                None => DiagnosticScope::Control,
            };
            let mut data = Zeroizing::new(bytes(&file).attach()?);
            audit_diagnostic(&self.session, &mut data, n, scope)
                .context(workflow_error::Artifact2)?;
            found = true;
        }
        verdict(found).attach()
    }
    fn diagnostics(&self, policy: &Upgrade, files: &[File], item: &mut Item) -> Result<()> {
        let mut names = BTreeMap::new();
        let current = self.source.attempt;
        let attempts = self
            .jobs
            .iter()
            .filter(|j| j.run_attempt <= current)
            .map(|j| j.run_attempt)
            .collect::<BTreeSet<_>>();
        if attempts.iter().map(|a| a.get()).ne(1..=current.get()) {
            item.issue(None, None, Status::Insufficient, Reason::MissingJob);
        }
        for n in attempts {
            for file in files.iter().filter(|f| {
                f.name.contains("diagnostic") && f.name.ends_with(&format!("-attempt-{n}"))
            }) {
                names.insert(file.name.clone(), (n, None));
            }
        }
        for name in &policy.required_diagnostic {
            let attempt = match name.rsplit_once("-attempt-") {
                Some((_, digits)) => digits
                    .parse::<RunAttempt>()
                    .map_err(|_| github_error::Mapping2.build())
                    .context(workflow_error::Github2)?,
                None => current,
            };
            if attempt > current {
                return github_error::Mapping2
                    .fail()
                    .context(workflow_error::Github2);
            }
            names.insert(name.clone(), (attempt, None));
        }
        for job in self.jobs.iter().filter(|j| {
            j.run_attempt <= current && !j.unassigned() && j.conclusion == Some(Outcome::Failure)
        }) {
            let n = job.run_attempt;
            if self
                .jobs
                .iter()
                .any(|first| first.name == job.name && job.copied_from(first))
            {
                continue;
            }
            if job.matches(&policy.jobs.verify_job) {
                names.insert(
                    format!("nixcache-verify-diagnostic-attempt-{n}"),
                    (n, Some(job.id)),
                );
            }
            if job.matches(&policy.jobs.publish_job) {
                names.insert(
                    format!("nixcache-publication-diagnostic-attempt-{n}"),
                    (n, Some(job.id)),
                );
            }
            for &system in &self.systems {
                if job.matches(&build(&policy.jobs.build_prefix, system).attach()?) {
                    names.insert(
                        format!("diagnostic-{system}-attempt-{n}"),
                        (n, Some(job.id)),
                    );
                }
            }
        }
        for (name, (attempt, job)) in names {
            let system = SystemArch::all().find(|s| name.contains(&format!("-{s}-")));
            if let Err(error) = self.diagnostic(files, &name, attempt, system).attach() {
                diagnostic!(
                    "核查第 {attempt} 次诊断，平台 {:?}，{}",
                    system,
                    render(&error)
                );
                item.issue(
                    job,
                    system,
                    status(&error),
                    Reason::Diagnostic {
                        attempt,
                        category: Failure::classify(&error),
                    },
                );
            }
        }
        Ok(())
    }

    fn required_job(&self, item: &mut Item, key: &JobId, system: Option<SystemArch>) {
        let mut matching = self
            .jobs
            .iter()
            .filter(|j| j.run_attempt == self.source.attempt && j.matches(key))
            .peekable();
        if matching.peek().is_none() {
            item.issue(None, system, Status::Insufficient, Reason::MissingJob);
        }
        for (index, job) in matching.enumerate() {
            if index > 0 {
                item.issue(Some(job.id), system, Status::Failed, Reason::DuplicateJob);
            }
            item.outcome(job, system);
            if job.runner_id.is_none_or(|id| id == 0)
                || job.started_at.is_none()
                || job.completed_at.is_none()
            {
                item.issue(
                    Some(job.id),
                    system,
                    Status::Insufficient,
                    Reason::MissingExecution,
                );
            }
            if self
                .jobs
                .iter()
                .any(|first| first.matches(key) && job.copied_from(first))
            {
                item.issue(Some(job.id), system, Status::Failed, Reason::CopiedJob);
            }
        }
    }
    fn check(&self, policy: &Upgrade, item: &mut Item) -> Result<()> {
        let n = self.source.attempt;
        match item.check {
            Check::Build => {
                for &system in &self.systems {
                    match build(&policy.jobs.build_prefix, system).attach() {
                        Ok(key) => self.required_job(item, &key, Some(system)),
                        Err(error) => item.error(None, Some(system), &error),
                    }
                }
                Ok(())
            }
            Check::Publication => {
                self.required_job(item, &policy.jobs.publish_job, None);
                self.publication(false).attach()
            }
            Check::FullVerification => {
                self.required_job(item, &policy.jobs.verify_job, None);
                self.publication(true).attach()?;
                let dir = self
                    .download(
                        &self.api.files(&self.run).attach()?,
                        &format!("nixcache-verified-full-attempt-{n}"),
                    )
                    .attach()?;
                verdict(bytes(&dir.path().join("verified")).attach()?.trim_ascii() == b"full")
                    .attach()
            }
            Check::Steps => {
                self.required_job(item, &policy.jobs.report_job, None);
                for job in self
                    .jobs
                    .iter()
                    .filter(|j| j.run_attempt <= n && j.conclusion != Some(Outcome::Skipped))
                {
                    // 本次报告作业的结论已与作业身份一起核对。
                    if job.run_attempt != n || !job.matches(&policy.jobs.report_job) {
                        item.outcome(job, None);
                    }
                    item.steps(job);
                }
                Ok(())
            }
            Check::Annotations => {
                for job in self.jobs.iter().filter(|j| j.run_attempt <= n) {
                    self.annotations(job, item);
                }
                Ok(())
            }
            Check::Review => self.followup(policy, item, true).attach(),
            Check::Timing => self.followup(policy, item, false).attach(),
            Check::Uploads => self
                .uploads(&policy.jobs, &self.api.files(&self.run).attach()?)
                .attach(),
            Check::Observation => self
                .observation(&self.api.files(&self.run).attach()?)
                .attach(),
            Check::Stages => self
                .stages(&policy.jobs, &self.api.files(&self.run).attach()?, item)
                .attach(),
            Check::Diagnostics => self
                .diagnostics(policy, &self.api.files(&self.run).attach()?, item)
                .attach(),
        }
    }
}
impl Upgrade {
    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        if in_actions() {
            return workflow_error::Environment2.fail();
        }
        let checks = self.checks.iter().copied().collect::<BTreeSet<_>>();
        if checks.len() != self.checks.len()
            || checks.contains(&Check::Review) != self.review_workflow.is_some()
            || checks.contains(&Check::Timing) != self.timing_workflow.is_some()
            || (!self.required_diagnostic.is_empty() && !checks.contains(&Check::Diagnostics))
        {
            return github_error::Mapping2
                .fail()
                .context(workflow_error::Github2);
        }
        let session =
            Run::new(ctx, Some(self.repo.clone()), None).context(workflow_error::Artifact2)?;
        let source = Identity::session(&session).attach()?;
        let systems = systems(ctx).attach()?;
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        let api = Reader {
            repo: &source.repository,
            token: &token,
        };
        let data = (|| -> Result<Data<'_>> {
            let run = api.run(source.run).attach()?;
            if !self.trust.accepts(&run) || run.run_attempt < source.attempt {
                return github_error::Origin2
                    .fail()
                    .context(workflow_error::Github2);
            }
            let jobs = api.jobs(source.run).attach()?;
            if !jobs.iter().any(|j| j.run_attempt == source.attempt) {
                return github_error::IncompleteHistory2
                    .fail()
                    .context(workflow_error::Github2);
            }
            Ok(Data {
                api,
                source: source.clone(),
                run,
                jobs,
                systems,
                session,
            })
        })()
        .attach();
        let mut results = Vec::new();
        for check in checks {
            let mut item = Item::new(check);
            match &data {
                Ok(current) => {
                    if let Err(error) = current.check(&self, &mut item).attach() {
                        item.error(None, None, &error);
                    }
                }
                Err(error) => item.error(None, None, error),
            }
            results.push(item);
        }
        let status = results
            .iter()
            .map(|r| r.status)
            .max()
            .context(github_error::Mapping2)
            .context(workflow_error::Github2)?;
        cli_result!(
            "{}",
            to_string(&Audit {
                source,
                status,
                checks: results
            })
            .context(workflow_error::Encode2)?
        );
        verdict(status == Status::Passed).attach()
    }
}
