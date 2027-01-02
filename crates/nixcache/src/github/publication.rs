//! 只按真实执行及本次交付的结果选择回执。签名和部分产物仍由统一发布重新核对。
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::symlink_metadata,
    path::PathBuf,
    thread::sleep,
    time::Duration,
};

use clap::{ArgAction, Args, ValueEnum};
use error2::prelude::*;
use nixcache_core::{
    JobId, Repository, RunAttempt, SystemArch, diagnostic, public_notice, public_warning,
};
use serde::{Deserialize, Serialize};
use serde_json::to_string;

use super::{
    Result,
    ci::{
        Annotation, Identity, Original, Trust, append, build, parse_systems, read, systems, write,
    },
    github, github_error,
    history::{Outcome, Reader, State, Task},
    request, workflow_error,
};
use crate::{
    artifact::{Run, write_new},
    diagnostic::render,
    inputs::Inputs,
    options::AuthTokenArgs,
    sample::CaptureResult,
};

#[derive(Args, Debug)]
pub struct OutcomeArgs {
    #[arg(long, value_enum)]
    build: Finish,
    #[arg(long, value_enum)]
    diagnostic: Finish,
    #[arg(long, value_enum)]
    capture: CaptureResult,
    #[arg(long)]
    output: PathBuf,
    #[arg(long)]
    result_file: PathBuf,
    #[arg(long)]
    summary: PathBuf,
}
impl OutcomeArgs {
    pub(super) fn run(self) -> Result<()> {
        let result = match (self.build, self.diagnostic, self.capture) {
            (Finish::Success, Finish::Skipped, CaptureResult::Complete) => ResultKind::Complete,
            (Finish::Failure, Finish::Success, CaptureResult::Partial) => ResultKind::Partial,
            (Finish::Failure, Finish::Success, CaptureResult::Empty) => ResultKind::Empty,
            _ => return workflow_error::SourceSelection2.fail(),
        };
        append(&self.summary, result.label()).attach()?;
        let marker = self.capture.label();
        write_new(&self.output, marker.as_bytes()).context(workflow_error::Artifact2)?;
        append(&self.result_file, &format!("result={marker}")).attach()?;
        if result == ResultKind::Complete {
            return Ok(());
        }
        public_notice!("本平台{}，保留构建失败结论。", result.label());
        github_error::Evidence2
            .fail()
            .context(workflow_error::Github2)
    }
}

#[derive(Args, Debug)]
pub struct Select {
    #[arg(long)]
    repo: Repository,
    #[arg(long)]
    build_prefix: JobId,
    #[arg(long)]
    result_file: PathBuf,
    #[arg(long)]
    summary: PathBuf,
    #[command(flatten)]
    auth: AuthTokenArgs,
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
enum ResultKind {
    Complete,
    Partial,
    Empty,
    Unfinished,
    Undiagnosed,
    Unassigned,
}
impl ResultKind {
    fn eligible(self) -> bool {
        matches!(self, Self::Complete | Self::Partial)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Complete => "成功，回执已交付",
            Self::Partial => "构建失败，已交付部分回执与诊断",
            Self::Empty => "无已实现产物",
            Self::Unfinished => "未完成",
            Self::Undiagnosed => "必需诊断未交付",
            Self::Unassigned => "未分配到 Runner",
        }
    }
}

// 托管调度失败没有单独的结构化原因码，仅在 Actions 适配层同时识别两条固定注解。
fn capacity_notes(notes: &[Annotation]) -> bool {
    notes.iter().any(|a| {
        a.message
            == "The job was not acquired by Runner of type hosted even after multiple attempts"
    }) && notes.iter().any(|a| {
        a.message
            .strip_prefix("Due to capacity constraints, jobs targeting ")
            .and_then(|s| s.strip_suffix(" runners may experience longer queue times."))
            .is_some_and(|label| !label.trim().is_empty())
    })
}
fn capacity(api: &Reader<'_>, job: &Task) -> Result<bool> {
    if !job.unassigned() || !matches!(job.conclusion, Some(Outcome::Failure | Outcome::Cancelled)) {
        return Ok(false);
    }
    Ok(capacity_notes(&api.annotations(job.id).attach()?))
}
fn original<'a>(jobs: &'a [Task], key: &JobId, attempt: RunAttempt) -> Result<&'a Task> {
    let mut seen = BTreeMap::new();
    for job in jobs
        .iter()
        .filter(|job| job.matches(key) && job.run_attempt <= attempt)
    {
        if job.status != State::Completed
            || job.steps.is_none()
            || seen.insert(job.run_attempt, job).is_some()
        {
            return github_error::Job2.fail().context(workflow_error::Github2);
        }
    }
    let current = *seen
        .get(&attempt)
        .context(github_error::Job2)
        .context(workflow_error::Github2)?;
    Ok(seen
        .into_values()
        .find(|job| current.copied_from(job))
        .unwrap_or(current))
}
fn receipt(system: SystemArch, job: &Task, files: &BTreeSet<&str>) -> Result<ResultKind> {
    let n = job.run_attempt;
    if !job.executed()
        || job.runner_id.is_none_or(|id| id == 0)
        || job.started_at.is_none()
        || job.completed_at.is_none()
        || job.started_at.map(|t| t.0) > job.completed_at.map(|t| t.0)
    {
        return workflow_error::SourceSelection2.fail();
    }
    let has = |name: String| files.contains(name.as_str());
    let markers = [
        (CaptureResult::Complete.label(), ResultKind::Complete),
        (CaptureResult::Partial.label(), ResultKind::Partial),
        (CaptureResult::Empty.label(), ResultKind::Empty),
    ]
    .into_iter()
    .filter_map(|(name, kind)| {
        has(format!("nixcache-outcome-{system}-{name}-attempt-{n}")).then_some(kind)
    })
    .collect::<Vec<_>>();
    let delivered = has(format!("nixcache-receipt-{system}-attempt-{n}"));
    let diagnostic = has(format!("diagnostic-{system}-attempt-{n}"));
    match (&markers[..], job.conclusion) {
        ([], Some(Outcome::Failure | Outcome::Cancelled | Outcome::TimedOut)) => {
            Ok(ResultKind::Unfinished)
        }
        ([ResultKind::Complete], Some(Outcome::Success)) => Ok(if delivered {
            ResultKind::Complete
        } else {
            ResultKind::Unfinished
        }),
        ([ResultKind::Partial], Some(Outcome::Failure)) if !delivered => Ok(ResultKind::Unfinished),
        ([ResultKind::Partial | ResultKind::Empty], Some(Outcome::Failure)) if !diagnostic => {
            Ok(ResultKind::Undiagnosed)
        }
        ([ResultKind::Partial], Some(Outcome::Failure)) if delivered => Ok(ResultKind::Partial),
        ([ResultKind::Empty], Some(Outcome::Failure)) if !delivered => Ok(ResultKind::Empty),
        _ => workflow_error::SourceSelection2.fail(),
    }
}
fn confirm_failure(
    api: &Reader<'_>,
    session: &Run<'_>,
    system: SystemArch,
    attempt: RunAttempt,
) -> Result<()> {
    use crate::artifact::confirm_partial;
    let run = session.id().context(workflow_error::Artifact2)?;
    let diagnostic = api
        .download(run, &format!("diagnostic-{system}-attempt-{attempt}"))
        .attach()?;
    let receipt = api
        .download(run, &format!("nixcache-receipt-{system}-attempt-{attempt}"))
        .attach()?;
    let source = diagnostic.path().join("build-diagnostic.enc");
    let body = receipt.path().join(format!("receipt-{system}.enc"));
    for file in [&source, &body] {
        if !symlink_metadata(file)
            .context(workflow_error::Io2)?
            .is_file()
        {
            return workflow_error::DiagnosticOrigin2.fail();
        }
    }
    confirm_partial(session, system, attempt, &body, &source).context(workflow_error::Artifact2)
}

impl Select {
    fn ready(
        &self,
        api: &Reader<'_>,
        id: &Identity,
        keys: &BTreeMap<SystemArch, JobId>,
    ) -> Result<Vec<Task>> {
        // 作业刚结束时平台可能尚未返回记录。仅重取列表，不重试结果核对。
        for seconds in [0, 2, 5, 10] {
            sleep(Duration::from_secs(seconds));
            match api.jobs(id.run).attach() {
                Ok(jobs)
                    if keys.values().all(|key| {
                        jobs.iter().any(|j| {
                            j.matches(key)
                                && j.run_attempt == id.attempt
                                && j.status == State::Completed
                                && j.steps.is_some()
                        })
                    }) =>
                {
                    return Ok(jobs);
                }
                Ok(_) => continue,
                Err(error) => diagnostic!("读取作业列表失败，{}", render(&error)),
            }
        }
        github_error::IncompleteHistory2
            .fail()
            .context(workflow_error::Github2)
    }

    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        let session =
            Run::new(ctx, Some(self.repo.clone()), None).context(workflow_error::Artifact2)?;
        let id = Identity::session(&session).attach()?;
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        let api = Reader {
            repo: &id.repository,
            token: &token,
        };
        let mut keys = BTreeMap::new();
        for system in systems(ctx).attach()? {
            keys.insert(system, build(&self.build_prefix, system).attach()?);
        }
        let jobs = self.ready(&api, &id, &keys).attach()?;
        let run = api.run(id.run).attach()?;
        if run.run_attempt != id.attempt {
            return workflow_error::Environment2.fail();
        }
        let files = api.files(&run).attach()?;
        let names = files
            .iter()
            .filter(|f| f.available())
            .map(|f| f.name.as_str())
            .collect();
        let mut rows = Vec::new();
        for (system, key) in keys {
            let job = original(&jobs, &key, id.attempt).attach()?;
            let kind = if capacity(&api, job).attach()? {
                ResultKind::Unassigned
            } else {
                receipt(system, job, &names).attach()?
            };
            let kind = if kind == ResultKind::Partial
                && let Err(error) =
                    confirm_failure(&api, &session, system, job.run_attempt).attach()
            {
                diagnostic!("平台 {system} 部分回执诊断不匹配，{}", render(&error));
                public_warning!("::warning::平台 {system} 无法核实失败诊断，已排除。");
                ResultKind::Undiagnosed
            } else {
                kind
            };
            rows.push((system, job.run_attempt, kind));
        }
        let round = rows
            .iter()
            .map(|r| r.1)
            .max()
            .context(workflow_error::MissingPlatforms2)?;
        let fresh = rows.iter().any(|r| r.1 == round && r.2.eligible());
        let mut attempts = BTreeMap::new();
        let mut summary = String::from("### 构建结果\n\n| 平台 | 原尝试 | 结果 |\n|---|---|---|");
        for (system, attempt, kind) in &rows {
            if fresh && kind.eligible() {
                attempts.insert(system, attempt);
            }
            summary.push_str(&format!("\n| {system} | {attempt} | {} |", kind.label()));
        }
        let capacity_only = rows.iter().any(|r| r.2 == ResultKind::Unassigned)
            && rows
                .iter()
                .all(|r| matches!(r.2, ResultKind::Unassigned | ResultKind::Complete));
        let systems = attempts
            .keys()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let json = to_string(&attempts).context(workflow_error::Encode2)?;
        append(&self.summary, &summary).attach()?;
        append(
            &self.result_file,
            &format!(
                "round={round}\nsystems={systems}\nattempts={json}\ncapacity-only={capacity_only}"
            ),
        )
        .attach()
    }
}

// 未执行 Action 的输出为空，不能与成功发布后的显式 false 混用。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Flag {
    Absent,
    Yes,
    No,
}
fn flag(raw: &str) -> Result<Flag> {
    match raw {
        "" => Ok(Flag::Absent),
        "true" => Ok(Flag::Yes),
        "false" => Ok(Flag::No),
        _ => github_error::Mapping2
            .fail()
            .context(workflow_error::Github2),
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Platforms(Vec<SystemArch>);
fn delivered(raw: &str) -> Result<Platforms> {
    if raw.is_empty() {
        return Ok(Platforms(Vec::new()));
    }
    parse_systems(raw).map(Platforms).attach()
}

#[derive(Debug, Args)]
pub struct Conclude {
    #[arg(long, required=true, action=ArgAction::Set)]
    capacity_only: bool,
    #[arg(long, value_enum)]
    finish: Finish,
    #[arg(long,value_parser=delivered)]
    expected: Platforms,
    #[arg(long,value_parser=delivered)]
    systems: Platforms,
    #[arg(long,value_parser=flag)]
    complete: Flag,
    #[arg(long,value_parser=flag)]
    failed: Flag,
    #[arg(long)]
    capacity_record: PathBuf,
    #[arg(long)]
    summary: PathBuf,
}
#[derive(Clone, Debug, ValueEnum)]
enum Finish {
    Success,
    Skipped,
    Failure,
    Cancelled,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapacityRecord {
    source: Identity,
}
impl Conclude {
    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        let source = Identity::current(ctx).attach()?;
        let success = matches!(self.finish, Finish::Success)
            && !self.systems.0.is_empty()
            && self.systems == self.expected
            && self.failed == Flag::No;
        if self.capacity_only
            && ((matches!(self.finish, Finish::Skipped)
                && self.expected.0.is_empty()
                && self.systems.0.is_empty()
                && self.complete == Flag::Absent
                && self.failed == Flag::Absent)
                || (success && self.complete == Flag::No))
        {
            append(
                &self.summary,
                "托管 Runner 容量不足，已核对其余平台，整轮保持失败。",
            )
            .attach()?;
            write(&self.capacity_record, &CapacityRecord { source }).attach()?;
        } else if success && self.complete == Flag::Yes && !self.capacity_only {
            return append(&self.summary, "全部平台构建成功，发布回执核验通过。").attach();
        } else {
            append(
                &self.summary,
                "构建或发布未全部成功。已发布产物保持可读，继续验收有效回执。",
            )
            .attach()?;
        }
        github_error::Evidence2
            .fail()
            .context(workflow_error::Github2)
    }
}

#[derive(Args, Debug)]
pub struct Capacity {
    #[command(flatten)]
    auth: AuthTokenArgs,
    #[arg(long)]
    build_prefix: JobId,
    #[arg(long)]
    publish_job: JobId,
    #[arg(long)]
    planning_job: JobId,
    #[command(flatten)]
    trust: Trust,
    /// 放开 macOS 未获分配时的次数限制，其他平台仍最多重试两次。
    #[arg(long)]
    retry_unassigned_macos: bool,
    #[command(subcommand)]
    mode: Mode,
}
#[derive(clap::Subcommand, Debug)]
enum Mode {
    Plan {
        #[arg(long)]
        result_file: PathBuf,
    },
    Recover {
        #[command(flatten)]
        original: Original,
        /// 只恢复固定输入。由调用方指定实际生成输入的作业。
        #[arg(long, requires = "inputs_job")]
        fixed_only: bool,
        #[arg(long, requires = "fixed_only")]
        inputs_job: Option<JobId>,
    },
}
impl Capacity {
    fn evaluate(&self, api: &Reader<'_>, id: &Identity) -> Result<Vec<String>> {
        let run = api.run(id.run).attach()?;
        if !self.trust.accepts(&run) || run.run_attempt != id.attempt {
            return Ok(Vec::new());
        }
        let jobs = api.jobs(id.run).attach()?;
        if let Mode::Recover {
            fixed_only,
            inputs_job,
            ..
        } = &self.mode
        {
            if run.status != State::Completed || run.conclusion != Some(Outcome::Failure) {
                return Ok(Vec::new());
            }
            if *fixed_only {
                let owner = original(
                    &jobs,
                    inputs_job
                        .as_ref()
                        .context(workflow_error::SourceSelection2)?,
                    id.attempt,
                )
                .attach()?;
                if owner.conclusion != Some(Outcome::Success) {
                    return workflow_error::SourceSelection2.fail();
                }
                let files = api.files(&run).attach()?;
                let Some(name) = files
                    .iter()
                    .filter(|f| f.available() && f.name.starts_with("nixcache-inputs-attempt-"))
                    .find(|f| f.name == format!("nixcache-inputs-attempt-{}", owner.run_attempt))
                else {
                    return workflow_error::SourceSelection2.fail();
                };
                let input = api.download(id.run, &name.name).attach()?;
                if !input.path().join("input.enc").is_file()
                    || input
                        .path()
                        .join("flake.lock.enc")
                        .try_exists()
                        .context(workflow_error::Io2)?
                {
                    return Ok(Vec::new());
                }
            }
        }
        let mut targets = Vec::new();
        // 前两次失败可以恢复所有平台，之后只向已经核实的 macOS 作业发送重跑请求。
        let limited = id.attempt.get() > 2;
        for j in jobs.iter().filter(|j| j.run_attempt == id.attempt) {
            if matches!(j.conclusion, Some(Outcome::Success | Outcome::Skipped)) {
                continue;
            }
            if j.matches(&self.planning_job) && matches!(self.mode, Mode::Plan { .. }) {
                continue;
            }
            if j.matches(&self.publish_job) && j.conclusion == Some(Outcome::Failure) {
                let dir = api
                    .download(id.run, &format!("nixcache-capacity-attempt-{}", id.attempt))
                    .attach()?;
                let marker: CapacityRecord = read(&dir.path().join("capacity.json")).attach()?;
                if marker.source != *id
                    || j.steps.as_ref().is_none_or(|steps| {
                        steps
                            .iter()
                            .filter(|step| {
                                !matches!(
                                    step.conclusion,
                                    Some(Outcome::Success | Outcome::Skipped)
                                )
                            })
                            .count()
                            != 1
                    })
                {
                    return Ok(Vec::new());
                }
                continue;
            }
            let Some(system) = SystemArch::all().find(|system| {
                j.name.as_str().split(" · ").next()
                    == Some(&format!("{} {system}", self.build_prefix))
            }) else {
                return Ok(Vec::new());
            };
            if j.status != State::Completed || !capacity(api, j).attach()? {
                return Ok(Vec::new());
            }
            if !limited
                || (self.retry_unassigned_macos
                    && matches!(system, SystemArch::Aarch64Darwin | SystemArch::X86_64Darwin))
            {
                targets.push(j.id.to_string());
            }
        }
        // 超过两次时禁止使用整轮重跑接口，以免连带重跑其他平台。
        if limited {
            targets.truncate(1);
        }
        Ok(targets)
    }

    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        let current = Identity::current(ctx).attach()?;
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        let api = Reader {
            repo: &current.repository,
            token: &token,
        };
        match &self.mode {
            Mode::Plan { result_file } => {
                let retry = !self.evaluate(&api, &current).attach()?.is_empty();
                append(result_file, &format!("retry={retry}")).attach()
            }
            Mode::Recover { original, .. } => {
                let source = original.identity(&current.repository);
                let ids = self.evaluate(&api, &source).attach()?;
                if ids.is_empty() {
                    public_notice!("未满足调度恢复条件。");
                    return Ok(());
                }
                let run = api.run(source.run).attach()?;
                if run.run_attempt != source.attempt
                    || run.status != State::Completed
                    || run.conclusion != Some(Outcome::Failure)
                    || !self.trust.accepts(&run)
                {
                    return Ok(());
                }
                let suffix = if let [job] = &ids[..] {
                    format!("jobs/{job}/rerun")
                } else {
                    format!("runs/{}/rerun-failed-jobs", source.run)
                };
                let url = format!("repos/{}/actions/{suffix}", api.repo);
                request(github(&token).args(["api", &url, "-X", "POST"]))
                    .attach()
                    .inspect_err(|_| public_warning!("恢复调度结果未知，请人工核对。"))?;
                Ok(())
            }
        }
    }
}
