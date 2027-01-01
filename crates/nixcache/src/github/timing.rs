//! 原运行结束后另行计时。来源标识与交付标识都随记录保存，展示文字不构成关联依据。
use super::{
    Result,
    ci::{Destination, Identity, Original, append, build, write},
    github_error,
    history::{Execution, Outcome, Reader, State, Task},
    workflow_error,
};
use crate::{display::seconds, inputs::Inputs, options::AuthTokenArgs};
use clap::{Args, Subcommand};
use error2::prelude::*;
use nixcache_core::{JobId, RunAttempt, SystemArch};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};
use time::{Duration, UtcDateTime};

#[derive(Debug, Args)]
pub(super) struct Jobs {
    #[arg(long)]
    pub build_prefix: JobId,
    #[arg(long)]
    pub publish_job: JobId,
    #[arg(long)]
    pub verify_job: JobId,
    #[arg(long)]
    pub report_job: JobId,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Platform {
    queue_ms: Option<u64>,
    elapsed_ms: Option<u64>,
    result: Outcome,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Attempt {
    attempt: RunAttempt,
    platforms: BTreeMap<SystemArch, Platform>,
    elapsed_ms: u64,
    parallel_ms: Option<u64>,
    after_build_ms: Option<u64>,
    overlap_ms: Option<u64>,
    publish_ms: Option<u64>,
    verify_ms: Option<u64>,
    report_ms: Option<u64>,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Record {
    pub source: Identity,
    pub delivery: Identity,
    completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sampled_at_ms: Option<u64>,
    total_ms: u64,
    first_queue_ms: Option<u64>,
    attempts: Vec<Attempt>,
}
fn duration(start: UtcDateTime, end: UtcDateTime) -> Result<u64> {
    let nanos = end
        .unix_timestamp_nanos()
        .checked_sub(start.unix_timestamp_nanos())
        .context(workflow_error::StatisticsOverflow2)?;
    // Actions 事件为 UTC，向下取到毫秒。反向时间区间不能算零。
    u64::try_from(nanos)
        .map(|n| n.div_euclid(1_000_000))
        .map_err(|_| github_error::Timing2.build())
        .context(workflow_error::Github2)
}
fn elapsed(start: Option<UtcDateTime>, end: Option<UtcDateTime>) -> Result<Option<u64>> {
    start
        .zip(end)
        .map(|(a, b)| duration(a, b))
        .transpose()
        .attach()
}
fn job_ms(jobs: &[&Task], name: &JobId, now: UtcDateTime) -> Result<Option<u64>> {
    let mut matches = jobs.iter().filter(|j| j.matches(name) && j.executed());
    let Some(job) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return github_error::Duplicate2
            .fail()
            .context(workflow_error::Github2);
    }
    // 复算原采样时，截断并行验收和报告在采样点之后的时间。
    elapsed(
        job.started_at.map(|a| a.0).filter(|at| *at <= now),
        job.completed_at
            .map(|a| a.0.min(now))
            .or((job.status == State::InProgress).then_some(now)),
    )
    .attach()
}
impl Jobs {
    fn measure(
        &self,
        attempt: RunAttempt,
        jobs: &[&Task],
        start: UtcDateTime,
        end: UtcDateTime,
    ) -> Result<Attempt> {
        let mut platforms = BTreeMap::new();
        let mut spans = Vec::new();
        for system in SystemArch::all() {
            let key = build(&self.build_prefix, system).attach()?;
            for job in jobs.iter().filter(|j| j.matches(&key)) {
                let start = job.started_at.filter(|_| job.executed()).map(|a| a.0);
                let finish = job.completed_at.map(|a| a.0);
                let queue_ms = elapsed(job.created_at.map(|a| a.0), start).attach()?;
                let elapsed_ms = elapsed(start, finish).attach()?;
                if let Some(span) = start.zip(finish) {
                    spans.push(span);
                }
                if platforms
                    .insert(
                        system,
                        Platform {
                            queue_ms,
                            elapsed_ms,
                            result: job.conclusion.unwrap_or(Outcome::Unknown),
                        },
                    )
                    .is_some()
                {
                    return github_error::Duplicate2
                        .fail()
                        .context(workflow_error::Github2);
                }
            }
        }
        let first = spans.iter().map(|s| s.0).min();
        let last = spans.iter().map(|s| s.1).max();
        let overlap_ms = if spans.len() >= 2 {
            let a = spans
                .iter()
                .map(|s| s.0)
                .max()
                .context(workflow_error::MissingPlatforms2)?;
            let b = spans
                .iter()
                .map(|s| s.1)
                .min()
                .context(workflow_error::MissingPlatforms2)?;
            Some(duration(a, b.max(a)).attach()?)
        } else {
            None
        };
        Ok(Attempt {
            attempt,
            platforms,
            elapsed_ms: duration(start, end).attach()?,
            parallel_ms: elapsed(first, last).attach()?,
            after_build_ms: elapsed(last, Some(end)).attach()?,
            overlap_ms,
            publish_ms: job_ms(jobs, &self.publish_job, end).attach()?,
            verify_ms: job_ms(jobs, &self.verify_job, end).attach()?,
            report_ms: job_ms(jobs, &self.report_job, end).attach()?,
        })
    }
    pub(super) fn record(
        &self,
        source: Identity,
        delivery: Identity,
        run: &Execution,
        jobs: &[Task],
        sample: Option<UtcDateTime>,
    ) -> Result<Record> {
        if source.repository != delivery.repository
            || source.repository != run.repository.full_name
            || source.run != run.id
            || source.attempt > run.run_attempt
        {
            return github_error::Origin2
                .fail()
                .context(workflow_error::Github2);
        }
        let mut groups = BTreeMap::<_, Vec<&Task>>::new();
        let mut seen = Vec::<&Task>::new();
        for job in jobs
            .iter()
            .filter(|j| j.run_attempt <= source.attempt && j.conclusion != Some(Outcome::Skipped))
        {
            if seen
                .iter()
                .any(|first| first.name == job.name && job.copied_from(first))
            {
                continue;
            }
            if job.run_id != source.run
                || (sample.is_none()
                    && (job.status != State::Completed || job.completed_at.is_none()))
            {
                return github_error::Timing2
                    .fail()
                    .context(workflow_error::Github2);
            }
            groups.entry(job.run_attempt).or_default().push(job);
            seen.push(job);
        }
        if groups.keys().map(|n| n.get()).ne(1..=source.attempt.get()) {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
        let created = run.created_at.0;
        let first = seen
            .iter()
            .filter(|j| j.executed())
            .filter_map(|j| j.started_at)
            .map(|a| a.0)
            .min();
        let mut last = created;
        let mut attempts = Vec::new();
        for (attempt, group) in groups {
            let start = if attempt.get() == 1 {
                created
            } else {
                group
                    .iter()
                    .filter_map(|j| j.created_at)
                    .map(|a| a.0)
                    .min()
                    .context(github_error::Timing2)
                    .context(workflow_error::Github2)?
            };
            let end = sample
                .filter(|_| attempt == source.attempt)
                .or_else(|| {
                    group
                        .iter()
                        .filter_map(|j| j.completed_at)
                        .map(|a| a.0)
                        .max()
                })
                .context(github_error::Timing2)
                .context(workflow_error::Github2)?;
            last = last.max(end);
            attempts.push(self.measure(attempt, &group, start, end).attach()?);
        }
        Ok(Record {
            source,
            delivery,
            completed: sample.is_none(),
            sampled_at_ms: sample
                .map(|at| duration(UtcDateTime::UNIX_EPOCH, at))
                .transpose()
                .attach()?,
            total_ms: duration(created, last).attach()?,
            first_queue_ms: elapsed(Some(created), first).attach()?,
            attempts,
        })
    }
}
impl Record {
    /// 由完整作业列表按记录中的采样时刻重算，拒绝空尝试、越界采样和改写的用时。
    pub(super) fn matches_sample(
        &self,
        source: &Identity,
        run: &Execution,
        jobs: &[Task],
        keys: &Jobs,
        systems: &[SystemArch],
    ) -> Result<bool> {
        if self.completed
            || self.source != *source
            || self.delivery != *source
            || !self.covered(systems)
        {
            return Ok(false);
        }
        let Some(ms) = self.sampled_at_ms else {
            return Ok(false);
        };
        let ms = i64::try_from(ms)
            .map_err(|_| github_error::Timing2.build())
            .context(workflow_error::Github2)?;
        let at = UtcDateTime::UNIX_EPOCH
            .checked_add(Duration::milliseconds(ms))
            .context(github_error::Timing2)
            .context(workflow_error::Github2)?;
        let mut report = jobs.iter().filter(|j| {
            j.run_attempt == source.attempt && j.matches(&keys.report_job) && j.executed()
        });
        let Some(job) = report.next() else {
            return Ok(false);
        };
        let (Some(begin), Some(end)) = (job.started_at, job.completed_at) else {
            return Ok(false);
        };
        if report.next().is_some() || at < begin.0 || at > end.0 {
            return Ok(false);
        }
        let expected = keys
            .record(source.clone(), source.clone(), run, jobs, Some(at))
            .attach()?;
        Ok(*self == expected)
    }
    pub(super) fn complete(&self, systems: &[SystemArch]) -> bool {
        self.completed
            && self.covered(systems)
            && self.attempts.last().is_some_and(|a| a.verify_ms.is_some())
    }
    fn covered(&self, systems: &[SystemArch]) -> bool {
        self.first_queue_ms.is_some()
            && self.attempts.last().is_some_and(|a| {
                a.attempt == self.source.attempt
                    && a.publish_ms.is_some()
                    && a.report_ms.is_some()
                    && a.platforms.len() == systems.len()
                    && systems.iter().all(|k| {
                        a.platforms.get(k).is_some_and(|p| {
                            p.elapsed_ms.is_some()
                                && p.queue_ms.is_some()
                                && p.result == Outcome::Success
                        })
                    })
            })
    }
    fn summary(&self) -> String {
        let show = |value: Option<u64>| {
            value.map_or_else(|| "未知".to_owned(), |v| format!("{} 秒", seconds(v)))
        };
        let mode = if self.completed {
            "终态"
        } else {
            "截至报告采样"
        };
        let mut out = format!(
            "### 原运行用时（{mode}）\n\n从创建到最后作业共 {} 秒，首次排队 {}。\n",
            seconds(self.total_ms),
            show(self.first_queue_ms)
        );
        for a in &self.attempts {
            out.push_str(&format!("\n第 {} 次尝试共 {} 秒，并行平台 {}，重叠 {}，构建后 {}，发布 {}，验收 {}，报告 {}。\n",a.attempt,seconds(a.elapsed_ms),show(a.parallel_ms),show(a.overlap_ms),show(a.after_build_ms),show(a.publish_ms),show(a.verify_ms),show(a.report_ms)));
            for (system, p) in &a.platforms {
                out.push_str(&format!(
                    "\n{system} 排队 {}，执行 {}，结果 {:?}。\n",
                    show(p.queue_ms),
                    show(p.elapsed_ms),
                    p.result
                ));
            }
        }
        out
    }
}
#[derive(Debug, Args)]
pub struct Timing {
    #[command(flatten)]
    jobs: Jobs,
    #[command(flatten)]
    auth: AuthTokenArgs,
    #[command(flatten)]
    dest: Destination,
    #[command(subcommand)]
    mode: Mode,
}
#[derive(Debug, Subcommand)]
enum Mode {
    Sample,
    Completed(Original),
}
impl Timing {
    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        let delivery = Identity::current(ctx).attach()?;
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        let api = Reader {
            repo: &delivery.repository,
            token: &token,
        };
        let (source, completed) = match self.mode {
            Mode::Sample => (delivery.clone(), false),
            Mode::Completed(origin) => (origin.identity(api.repo), true),
        };
        let run = api.run(source.run).attach()?;
        let jobs = api.jobs(source.run).attach()?;
        let value = self
            .jobs
            .record(
                source,
                delivery,
                &run,
                &jobs,
                (!completed).then(UtcDateTime::now),
            )
            .attach()?;
        write(&self.dest.output, &value).attach()?;
        append(&self.dest.summary, &value.summary()).attach()
    }
}

#[derive(Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewRecord {
    pub source: Identity,
    pub delivery: Identity,
    pub result: Outcome,
}
#[derive(Debug, Args)]
pub struct Review {
    #[command(flatten)]
    original: Original,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, value_delimiter = ',', required = true)]
    results: Vec<JobResult>,
}
#[derive(Clone, Debug, clap::ValueEnum, Eq, PartialEq, Ord, PartialOrd)]
enum JobResult {
    Success,
    Skipped,
    Failure,
    Cancelled,
}
impl Review {
    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        let delivery = Identity::current(ctx).attach()?;
        let source = self.original.identity(&delivery.repository);
        let statuses = self.results.into_iter().collect::<BTreeSet<_>>();
        let result = if statuses.contains(&JobResult::Failure) {
            Outcome::Failure
        } else if statuses.contains(&JobResult::Cancelled) {
            Outcome::Cancelled
        } else if statuses.contains(&JobResult::Success) {
            Outcome::Success
        } else {
            Outcome::Skipped
        };
        write(
            &self.output,
            &ReviewRecord {
                source,
                delivery,
                result,
            },
        )
        .attach()
    }
}
