//! 按完整运行列表清点发布候选。报告与凭证均可能缺失，不能按附件反推分母。
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    result,
    str::FromStr,
};

use error2::prelude::*;
use nixcache_core::{JobId, Repository, RunAttempt, RunId, json::from_slice, timestamp};
use serde::{Deserialize, Serialize};
use time::UtcDateTime;

use super::{
    GithubError, Result,
    ci::{Branch, EventName},
    github, github_error,
    inputs::page_count,
    request, workflow_error,
};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[must_use]
pub struct Workflow(String);
impl FromStr for Workflow {
    type Err = GithubError;

    fn from_str(raw: &str) -> result::Result<Self, Self::Err> {
        if !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !matches!(raw.rsplit_once('.'), Some((stem, "yml" | "yaml")) if !stem.is_empty())
        {
            return github_error::Mapping2.fail();
        }
        Ok(Self(raw.to_owned()))
    }
}
impl Workflow {
    pub(crate) fn path(&self) -> String {
        format!(".github/workflows/{}", self.0)
    }
}

#[derive(Clone, Debug)]
#[must_use]
pub struct Mapping {
    workflow: Workflow,
    job: JobId,
}
impl FromStr for Mapping {
    type Err = GithubError;

    fn from_str(raw: &str) -> result::Result<Self, Self::Err> {
        let (workflow, name) = raw.split_once('=').context(github_error::Mapping2)?;
        let job = name
            .parse::<JobId>()
            .map_err(|_| github_error::Mapping2.build())?;
        Ok(Self {
            workflow: workflow.parse::<Workflow>().attach()?,
            job,
        })
    }
}

#[derive(Debug)]
#[must_use]
pub(crate) struct Candidate {
    pub run: RunId,
    pub attempt: RunAttempt,
    pub earliest: UtcDateTime,
    pub latest: UtcDateTime,
    pub possible: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct At(pub(crate) UtcDateTime);
impl TryFrom<String> for At {
    type Error = GithubError;

    fn try_from(value: String) -> result::Result<Self, Self::Error> {
        timestamp::parse(&value)
            .map(Self)
            .context(github_error::Mapping2)
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Completed,
    InProgress,
    #[serde(other)]
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Success,
    Skipped,
    Cancelled,
    Failure,
    TimedOut,
    #[serde(other)]
    Unknown,
}
#[derive(Debug, Deserialize)]
pub(crate) struct Repo {
    pub id: NonZeroU64,
    pub full_name: Repository,
}
#[derive(Debug, Deserialize)]
pub(crate) struct Execution {
    pub id: RunId,
    pub run_attempt: RunAttempt,
    pub path: String,
    pub status: State,
    pub conclusion: Option<Outcome>,
    pub created_at: At,
    pub updated_at: At,
    pub repository: Repo,
    pub head_repository: Option<Repo>,
    pub head_branch: Option<Branch>,
    pub head_sha: String,
    pub event: EventName,
}
#[derive(Deserialize)]
struct Runs {
    total_count: usize,
    workflow_runs: Vec<Execution>,
}
#[derive(Deserialize)]
struct Jobs {
    total_count: usize,
    jobs: Vec<Task>,
}
#[derive(Debug, Deserialize)]
pub(crate) struct Step {
    pub conclusion: Option<Outcome>,
}
#[derive(Debug, Deserialize)]
pub(crate) struct Task {
    pub id: NonZeroU64,
    pub run_id: RunId,
    pub run_attempt: RunAttempt,
    pub name: JobId,
    pub status: State,
    pub conclusion: Option<Outcome>,
    pub created_at: Option<At>,
    pub started_at: Option<At>,
    pub completed_at: Option<At>,
    pub steps: Option<Vec<Step>>,
    pub runner_id: Option<u64>,
    pub runner_name: Option<String>,
}
impl Task {
    pub(crate) fn matches(&self, job: &JobId) -> bool {
        self.name == *job
            || self
                .name
                .as_str()
                .split_once(" · ")
                .is_some_and(|(key, _)| key == job.as_str())
    }

    pub(crate) fn unassigned(&self) -> bool {
        self.runner_id == Some(0)
            && self.runner_name.as_ref().is_none_or(String::is_empty)
            && self.steps.as_ref().is_some_and(Vec::is_empty)
    }

    pub(crate) fn executed(&self) -> bool {
        self.conclusion != Some(Outcome::Skipped)
            && (self.runner_id.is_some_and(|id| id > 0)
                || self
                    .runner_name
                    .as_ref()
                    .is_some_and(|name| !name.is_empty())
                || self.steps.as_ref().is_some_and(|steps| !steps.is_empty()))
    }

    // 失败作业重跑时会为其他作业复制编号。仅接受有执行证据、时刻齐全的原始记录。
    pub(crate) fn copied_from(&self, other: &Self) -> bool {
        self.run_attempt > other.run_attempt
            && other.run_id == self.run_id
            && self.runner_id.is_some_and(|runner| runner > 0)
            && self.runner_id == other.runner_id
            && self.started_at.is_some()
            && self.completed_at.is_some()
            && self.started_at == other.started_at
            && self.completed_at == other.completed_at
            && self.conclusion == other.conclusion
            && other.status == State::Completed
            && self.status == State::Completed
    }
}
pub(crate) struct Reader<'a> {
    pub repo: &'a Repository,
    pub token: &'a str,
}
impl Reader<'_> {
    pub(crate) fn pages(&self, query: &str) -> Result<Vec<u8>> {
        let url = format!("repos/{}/{query}", self.repo);
        request(github(self.token).args(["api", "--paginate", "--slurp", &url])).attach()
    }

    pub(crate) fn run(&self, id: RunId) -> Result<Execution> {
        let url = format!("repos/{}/actions/runs/{id}", self.repo);
        let item: Execution =
            from_slice(&request(github(self.token).args(["api", &url])).attach()?)
                .context(workflow_error::Decode2)?;
        if item.id != id || item.repository.full_name != *self.repo {
            return github_error::Origin2
                .fail()
                .context(workflow_error::Github2);
        }
        Ok(item)
    }

    pub(crate) fn runs(&self, workflow: &Workflow) -> Result<Vec<Execution>> {
        let raw = self
            .pages(&format!(
                "actions/workflows/{}/runs?per_page=100",
                workflow.0
            ))
            .attach()?;
        let pages: Vec<Runs> = from_slice(&raw).context(workflow_error::Decode2)?;
        page_count(&pages, |p| (p.total_count, p.workflow_runs.len())).attach()?;
        let mut seen = BTreeSet::new();
        let mut runs = Vec::new();
        for run in pages.into_iter().flat_map(|p| p.workflow_runs) {
            if !seen.insert(run.id)
                || run.repository.full_name != *self.repo
                || run.path != workflow.path()
                || run.updated_at.0 < run.created_at.0
            {
                return github_error::IncompleteHistory2
                    .fail()
                    .context(workflow_error::Github2);
            }
            runs.push(run);
        }
        Ok(runs)
    }

    pub(crate) fn jobs(&self, run: RunId) -> Result<Vec<Task>> {
        let raw = self
            .pages(&format!("actions/runs/{run}/jobs?filter=all&per_page=100"))
            .attach()?;
        tasks(run, &raw).attach()
    }
}
fn tasks(run: RunId, bytes: &[u8]) -> Result<Vec<Task>> {
    let pages: Vec<Jobs> = from_slice(bytes).context(workflow_error::Decode2)?;
    page_count(&pages, |p| (p.total_count, p.jobs.len())).attach()?;
    let mut seen = BTreeSet::new();
    let mut jobs = Vec::new();
    for task in pages.into_iter().flat_map(|p| p.jobs) {
        if task.run_id != run || !seen.insert(task.id) {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
        jobs.push(task);
    }
    jobs.sort_by_key(|task| task.run_attempt);
    Ok(jobs)
}

// 无作业的尝试只在独立的尝试记录和分页清单一致时可排除。
fn cancelled_without_jobs(api: &Reader<'_>, run: &Execution, attempt: RunAttempt) -> Result<()> {
    let url = format!(
        "repos/{}/actions/runs/{}/attempts/{attempt}",
        api.repo, run.id
    );
    let raw = request(github(api.token).args(["api", &url])).attach()?;
    let detail: Execution = from_slice(&raw).context(workflow_error::Decode2)?;
    if detail.id != run.id
        || detail.run_attempt != attempt
        || detail.repository.full_name != *api.repo
        || detail.path != run.path
        || detail.head_sha != run.head_sha
        || detail.status != State::Completed
        || detail.conclusion != Some(Outcome::Cancelled)
    {
        return github_error::IncompleteHistory2
            .fail()
            .context(workflow_error::Github2);
    }
    let pages = api
        .pages(&format!(
            "actions/runs/{}/attempts/{attempt}/jobs?per_page=100",
            run.id
        ))
        .attach()?;
    if !tasks(run.id, &pages).attach()?.is_empty() {
        return github_error::IncompleteHistory2
            .fail()
            .context(workflow_error::Github2);
    }
    Ok(())
}
fn classify(
    run: &Execution,
    jobs: &[Task],
    name: &JobId,
    now: UtcDateTime,
    confirm_empty: impl Fn(RunAttempt) -> Result<()>,
) -> Result<Vec<Candidate>> {
    let mut publishing = BTreeMap::new();
    for job in jobs {
        if job.run_attempt > run.run_attempt
            || (job.matches(name) && publishing.insert(job.run_attempt, job).is_some())
        {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
    }
    let mut found = Vec::new();
    // 先核对有界的实际作业集合，缺一整次尝试时不得信任清点结果。
    let attempts: BTreeSet<_> = jobs.iter().map(|job| job.run_attempt).collect();
    for n in 1..=run.run_attempt.get() {
        let attempt = RunAttempt::try_from(n).context(workflow_error::Value2)?;
        if !attempts.contains(&attempt) {
            confirm_empty(attempt).attach()?;
        }
    }
    for attempt in attempts {
        let mut earliest = run.created_at.0;
        let mut latest = if run.status == State::Completed {
            run.updated_at.0
        } else {
            now
        };
        let possible = if let Some(job) = publishing.get(&attempt) {
            earliest = job.started_at.map_or(earliest, |at| at.0);
            latest = job.completed_at.map_or(latest, |at| at.0);
            !(job.status == State::Completed
                && (job.conclusion == Some(Outcome::Skipped)
                    || job.unassigned()
                    || publishing.values().any(|earlier| job.copied_from(earlier))))
        } else {
            // 运行元数据在作业结束很久后仍可更新。完整列表的执行区间才是冻结时刻的边界。
            let rows = jobs.iter().filter(|job| job.run_attempt == attempt);
            if run.status == State::Completed
                && rows
                    .clone()
                    .all(|j| j.status == State::Completed && j.completed_at.is_some())
            {
                if let Some(at) = rows
                    .clone()
                    .filter_map(|j| j.completed_at)
                    .map(|at| at.0)
                    .max()
                {
                    latest = at;
                }
                if rows.clone().all(|j| j.started_at.is_some())
                    && let Some(at) = rows.filter_map(|j| j.started_at).map(|at| at.0).min()
                {
                    earliest = at;
                }
            }
            // 映射从未出现时不能确认发布范围。先前匹配过且完整列表仅重跑其他作业则不重复清点。
            publishing.is_empty() || run.status != State::Completed
        };
        if possible && earliest > latest {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
        found.push(Candidate {
            run: run.id,
            attempt,
            earliest,
            latest,
            possible,
        });
    }
    Ok(found)
}

pub(crate) fn candidates(
    repo: &Repository,
    token: &str,
    mappings: &[Mapping],
    since: UtcDateTime,
    now: UtcDateTime,
) -> Result<Vec<Candidate>> {
    let api = Reader { repo, token };
    let mut workflows = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    if mappings.is_empty() || since > now {
        return github_error::Mapping2
            .fail()
            .context(workflow_error::Github2);
    }
    for mapping in mappings {
        if !workflows.insert(&mapping.workflow) {
            return github_error::Duplicate2
                .fail()
                .context(workflow_error::Github2);
        }
        // 不能用 created 过滤，否则跨日重跑旧运行会被悄悄漏掉。
        for run in api.runs(&mapping.workflow).attach()? {
            if !seen.insert(run.id) {
                return github_error::Duplicate2
                    .fail()
                    .context(workflow_error::Github2);
            }
            if run.created_at.0 > now
                || (run.status == State::Completed && run.updated_at.0 < since)
            {
                continue;
            }
            let jobs = api.jobs(run.id).attach()?;
            result.extend(
                classify(&run, &jobs, &mapping.job, now, |attempt| {
                    cancelled_without_jobs(&api, &run, attempt).attach()
                })
                .attach()?
                .into_iter()
                .filter(|item| item.latest >= since && item.earliest <= now),
            );
        }
    }
    Ok(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pages_cover_failed_partial_publication_and_report_rerun() {
        let run:Execution=from_slice(br#"{"id":42,"repository":{"id":7,"full_name":"team/work"},"event":"schedule","head_sha":"ab","path":".github/workflows/x.yml","run_attempt":3,"status":"completed","created_at":"2026-02-01T00:00:00Z","updated_at":"2026-02-04T00:00:00Z"}"#).unwrap();
        let bytes=br#"[{"total_count":3,"jobs":[
            {"id":10,"run_id":42,"run_attempt":1,"name":"pub","status":"completed","runner_id":1,"conclusion":"failure","started_at":"2026-02-01T23:59:59Z","completed_at":"2026-02-02T00:00:01Z"}]},
            {"total_count":3,"jobs":[{"id":11,"run_id":42,"run_attempt":2,"name":"pub","status":"completed","runner_id":2,"conclusion":"success","started_at":"2026-02-03T10:00:00Z","completed_at":"2026-02-03T10:00:01Z"},
            {"id":12,"run_id":42,"run_attempt":3,"name":"pub","status":"completed","runner_id":2,"conclusion":"success","started_at":"2026-02-03T10:00:00Z","completed_at":"2026-02-03T10:00:01Z"}]}]"#;
        let jobs = tasks(run.id, bytes).unwrap();
        let items = classify(
            &run,
            &jobs,
            &"pub".parse().unwrap(),
            run.updated_at.0,
            |_| panic!(),
        )
        .unwrap();
        assert_eq!(
            items.iter().map(|c| c.possible).collect::<Vec<_>>(),
            [true, true, false]
        );
        assert_ne!(items[0].earliest.date(), items[0].latest.date());
        assert!(tasks(run.id, br#"[{"total_count":1,"jobs":[]}]"#).is_err());
        assert!(
            classify(
                &run,
                &jobs[1..],
                &"pub".parse().unwrap(),
                run.updated_at.0,
                |_| workflow_error::SourceSelection2.fail()
            )
            .is_err()
        );
        let candidates = classify(
            &run,
            &jobs[1..],
            &"pub".parse().unwrap(),
            run.updated_at.0,
            |attempt| {
                assert_eq!(attempt.get(), 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(candidates.len(), 2);
    }
}
