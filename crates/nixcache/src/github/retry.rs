//! 查询和派发前两次核对原始来源，同版工具独立核对签名账本及材料。
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

use clap::{Args, ValueEnum};
use error2::prelude::*;
use nixcache_core::{
    JobId, Repository, SnapshotRetry, diagnostic, json::from_slice, public_notice, public_warning,
};
use serde::Deserialize;
use serde_json::to_string;
use serde_saphyr::{MergeKeyPolicy, from_slice_with_options, options};

use super::{
    Plan, Result,
    ci::{Identity, Original, Trust, append},
    github, github_error,
    history::{Execution, Outcome, Reader, State},
    request, workflow_error,
};
use crate::{
    diagnostic::render, inputs::Inputs, options::AuthTokenArgs, production::publication_time,
};

#[derive(Deserialize)]
struct Definition {
    jobs: BTreeMap<JobId, JobDefinition>,
}

#[derive(Deserialize)]
struct JobDefinition {
    // 调用可复用工作流的其他作业没有 steps。
    #[serde(default)]
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    uses: Option<String>,
}

/// 原工作流只作为数据读取。仅指定作业的唯一验收步骤可以证明发行身份。
fn same_release(bytes: &[u8], job: &JobId, repository: &Repository) -> Result<bool> {
    let options = options! { merge_keys: MergeKeyPolicy::Error, with_snippet: false };
    let definition: Definition = from_slice_with_options(bytes, options)
        .context(github_error::WorkflowDefinition2)
        .context(workflow_error::Github2)?;
    let Some(verify) = definition.jobs.get(job) else {
        return Ok(false);
    };
    let mut releases = verify.steps.iter().filter_map(|step| {
        let (action, tag) = step.uses.as_deref()?.split_once('@')?;
        let owner = action.strip_suffix("/actions/verify")?;
        owner
            .eq_ignore_ascii_case(repository.as_str())
            .then_some(tag)
    });
    Ok(
        releases.next() == Some(concat!("v", env!("CARGO_PKG_VERSION")))
            && releases.next().is_none(),
    )
}

#[derive(Debug, Args)]
struct Policy {
    #[command(flatten)]
    trust: Trust,
    #[arg(long)]
    tool_repository: Repository,
    #[arg(long)]
    verify_job: JobId,
}
impl Policy {
    fn release(&self, api: &Reader<'_>, run: &Execution) -> Result<bool> {
        let path = self.trust.workflow.path();
        let url = format!("repos/{}/contents/{path}?ref={}", api.repo, run.head_sha);
        let bytes = request(github(api.token).args([
            "api",
            &url,
            "-H",
            "Accept: application/vnd.github.raw+json",
        ]))
        .attach()?;
        same_release(&bytes, &self.verify_job, &self.tool_repository).attach()
    }

    fn target(&self, api: &Reader<'_>, plan: SnapshotRetry) -> Result<Option<Plan>> {
        if !plan.active(publication_time()) {
            return Ok(None);
        }
        let run = api.run(plan.run()).attach()?;
        if run.run_attempt != plan.attempt()
            || run.status != State::Completed
            || run.conclusion != Some(Outcome::Failure)
            || !self.trust.accepts(&run)
            || !self.release(api, &run).attach()?
        {
            return Ok(None);
        }
        let jobs = api.jobs(run.id).attach()?;
        let mut matched = jobs
            .iter()
            .filter(|j| j.run_attempt == plan.attempt() && j.matches(&self.verify_job));
        let Some(job) = matched.next() else {
            return Ok(None);
        };
        if matched.next().is_some() {
            return github_error::Duplicate2
                .fail()
                .context(workflow_error::Github2);
        }
        if job.status != State::Completed || job.conclusion != Some(Outcome::Failure) {
            return Ok(None);
        }
        let files = api.files(&run).attach()?;
        for name in [
            format!("nixcache-repair-attempt-{}", plan.attempt()),
            format!("nixcache-snapshot-attempt-{}", plan.round()),
        ] {
            if !files.iter().any(|f| f.name == name && f.available()) {
                return Ok(None);
            }
        }
        Ok(Some(Plan {
            snapshot: plan,
            job: job.id,
        }))
    }
}

#[derive(Debug, Args)]
pub struct Origin {
    #[command(flatten)]
    policy: Policy,
    #[command(flatten)]
    auth: AuthTokenArgs,
    #[command(flatten)]
    original: Original,
    #[arg(long)]
    result_file: PathBuf,
}
impl Origin {
    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        let id = Identity::current(ctx).attach()?;
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        let api = Reader {
            repo: &id.repository,
            token: &token,
        };
        let run = api.run(self.original.source_run).attach()?;
        if !self.policy.trust.accepts(&run)
            || run.run_attempt != self.original.source_attempt
            || run.status != State::Completed
            || run.conclusion != Some(Outcome::Failure)
        {
            return github_error::Origin2
                .fail()
                .context(workflow_error::Github2);
        }
        let files = api.files(&run).attach()?;
        if let Some(file) = files
            .iter()
            .find(|f| f.name == format!("nixcache-repair-attempt-{}", run.run_attempt))
        {
            if !file.available() {
                return github_error::Origin2
                    .fail()
                    .context(workflow_error::Github2);
            }
            let jobs = api.jobs(run.id).attach()?;
            let matches: Vec<_> = jobs
                .iter()
                .filter(|j| j.run_attempt == run.run_attempt && j.matches(&self.policy.verify_job))
                .collect();
            if !matches!(matches.as_slice(),[job] if job.status==State::Completed && job.conclusion==Some(Outcome::Failure))
            {
                return github_error::Job2.fail().context(workflow_error::Github2);
            }
            if self.policy.release(&api, &run).attach()? {
                append(
                    &self.result_file,
                    &format!("artifact={}\ncompatible=true", file.id),
                )
                .attach()?;
            } else {
                public_notice!("工具发行版不同，跳过该次修复。");
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, ValueEnum)]
enum Mode {
    Select,
    Preflight,
}
#[derive(Debug, Args)]
pub struct Recheck {
    #[command(flatten)]
    policy: Policy,
    #[command(flatten)]
    auth: AuthTokenArgs,
    #[arg(long)]
    input: PathBuf,
    #[arg(long)]
    result_file: PathBuf,
    #[arg(value_enum)]
    mode: Mode,
}
impl Recheck {
    pub(super) fn run(self, ctx: &Inputs) -> Result<()> {
        let id = Identity::current(ctx).attach()?;
        let token = self.auth.resolve_token().context(workflow_error::Cli2)?;
        let api = Reader {
            repo: &id.repository,
            token: &token,
        };
        let items = match self.mode {
            Mode::Select => from_slice::<Vec<SnapshotRetry>>(
                &fs::read(&self.input).context(workflow_error::Io2)?,
            )
            .context(workflow_error::Decode2)?
            .into_iter()
            .map(|item| (item, None))
            .collect::<Vec<_>>(),
            Mode::Preflight => super::plans(&self.input)
                .attach()?
                .into_iter()
                .map(|p| (p.snapshot, Some(p.job)))
                .collect(),
        };
        let mut plans = Vec::new();
        let mut seen = BTreeSet::new();
        let mut failed = false;
        for (item, expected) in items {
            if !seen.insert((item.run(), item.round())) {
                return github_error::Duplicate2
                    .fail()
                    .context(workflow_error::Github2);
            }
            match self.policy.target(&api, item).attach() {
                Ok(Some(plan)) if expected.is_none_or(|id| id == plan.job) => plans.push(plan),
                Ok(_) => public_notice!("原运行、版本或附件已不符合复验条件，跳过。"),
                Err(error) => {
                    diagnostic!("无法核实原作业，{}", render(&error));
                    public_warning!("无法核实原作业，未发出该次复验请求。");
                    failed = true;
                }
            }
        }
        if !failed || !plans.is_empty() {
            append(
                &self.result_file,
                &format!(
                    "plans={}",
                    to_string(&plans).context(workflow_error::Encode2)?
                ),
            )
            .attach()?;
        }
        if failed {
            return github_error::Incomplete2
                .fail()
                .context(workflow_error::Github2);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use error2::prelude::*;

    use super::{JobId, Repository, Result, same_release};

    fn check(source: &str) -> Result<bool> {
        let job = JobId::try_from("verify").unwrap();
        let repo = "fixture/tool".parse::<Repository>().unwrap();
        same_release(source.as_bytes(), &job, &repo).attach()
    }

    #[test]
    fn release_is_selected_by_job_step_and_exact_tag() {
        let tag = concat!("v", env!("CARGO_PKG_VERSION"));
        let source = format!(
            "jobs:
  call:
    uses: fixture/tool/.github/workflows/other.yml@main
  other:
    steps:
      - uses: fixture/tool/actions/verify@old
  verify:
    steps:
      - run: |
          uses: fixture/tool/actions/verify@{tag}
      - uses: 'Fixture/Tool/actions/verify@{tag}' # release"
        );
        assert!(check(&source).unwrap());
        for wrong in [
            "fixture/tool/actions/verify@main",
            "other/tool/actions/verify@main",
        ] {
            let replaced = source.replace(&format!("Fixture/Tool/actions/verify@{tag}"), wrong);
            assert!(!check(&replaced).unwrap());
        }
        assert!(!check(&source.replace("  verify:", "  skipped:")).unwrap());
        let duplicate = format!("{source}\n      - uses: fixture/tool/actions/verify@{tag}");
        assert!(!check(&duplicate).unwrap());
    }

    #[test]
    fn ambiguous_workflow_definitions_are_rejected() {
        for source in [
            "jobs: {verify: {steps: []}, verify: {steps: []}}",
            "jobs: {verify: {steps: [{uses: first, uses: second}]}}",
            "jobs: {verify: {<<: {steps: []}}}",
            "jobs: [",
        ] {
            assert!(check(source).is_err(), "{source}");
        }
    }
}
