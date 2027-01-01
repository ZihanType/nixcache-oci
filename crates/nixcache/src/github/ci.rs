//! CI 专用操作按读、写、调度分开，传递的是平台身份和操作参数。
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::Write,
    num::NonZeroU64,
    path::{Path, PathBuf},
    result,
    str::FromStr,
};

use clap::{Args, Subcommand};
use error2::prelude::*;
use nixcache_core::{JobId, Repository, RunAttempt, RunId, SystemArch, json::from_slice};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::to_vec;
use tempfile::{TempDir, tempdir};

use super::{
    GithubError, Result, Run, facts, github, github_error,
    history::{Execution, Reader, Workflow},
    inputs::page_count,
    publication, request, retry, source, timing, upgrade, workflow_error,
};
use crate::{artifact::write_new, inputs::Inputs};

#[derive(Debug, Subcommand)]
pub enum Ci {
    /// 返回已核实的全平台完整验收时间，由调用方另行选择验收级别
    History(facts::History),
    /// 核对本平台的构建、诊断和捕获结果，交付标记并保留构建失败
    Outcome(publication::OutcomeArgs),
    /// 核对平台实际执行、回执结果和必需的失败诊断
    Select(publication::Select),
    /// 保留已发布的成果，同时判定整轮构建结论
    Conclude(publication::Conclude),
    /// 只读核对原验收任务和修复附件
    Origin(retry::Origin),
    /// 核对签名账本中的复验候选或已领取的计划
    Recheck(retry::Recheck),
    /// 核实托管 Runner 容量注解，按明确选择的模式安排恢复
    Capacity(publication::Capacity),
    /// 汇总当前采样或原运行终态计时
    Timing(timing::Timing),
    /// 交付与原运行、原尝试绑定的后续复核记录
    Review(timing::Review),
    /// 本机只读核实原运行、附件、后续复核和计时
    Upgrade(upgrade::Upgrade),
    /// 固定输入、密封与还原预热锁文件、登记并核实构建目标
    #[command(subcommand)]
    Source(source::Source),
}
impl Ci {
    pub(crate) fn run(self, ctx: &Inputs) -> Result<()> {
        match self {
            Self::History(args) => args.run(ctx).attach(),
            Self::Outcome(args) => args.run().attach(),
            Self::Select(args) => args.run(ctx).attach(),
            Self::Conclude(args) => args.run(ctx).attach(),
            Self::Origin(args) => args.run(ctx).attach(),
            Self::Recheck(args) => args.run(ctx).attach(),
            Self::Capacity(args) => args.run(ctx).attach(),
            Self::Timing(args) => args.run(ctx).attach(),
            Self::Review(args) => args.run(ctx).attach(),
            Self::Upgrade(args) => args.run(ctx).attach(),
            Self::Source(args) => args.run(ctx).attach(),
        }
    }
}

pub(super) fn append(path: &Path, text: &str) -> Result<()> {
    let mut out = OpenOptions::new()
        .append(true)
        .open(path)
        .context(workflow_error::Io2)?;
    writeln!(out, "{text}").context(workflow_error::Io2)
}
pub(super) fn write(path: &Path, value: &impl Serialize) -> Result<()> {
    write_new(path, &to_vec(value).context(workflow_error::Encode2)?)
        .context(workflow_error::Artifact2)
}
pub(super) fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    if !fs::symlink_metadata(path)
        .context(workflow_error::Io2)?
        .is_file()
    {
        return github_error::Origin2
            .fail()
            .context(workflow_error::Github2);
    }
    from_slice(&fs::read(path).context(workflow_error::Io2)?).context(workflow_error::Decode2)
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[must_use]
pub(super) struct Identity {
    pub repository: Repository,
    pub run: RunId,
    pub attempt: RunAttempt,
}
impl Identity {
    pub(super) fn current(ctx: &Inputs) -> Result<Self> {
        let run = Run::new(ctx, None, None).context(workflow_error::Artifact2)?;
        Self::session(&run).attach()
    }

    pub(super) fn session(run: &Run<'_>) -> Result<Self> {
        Ok(Self {
            repository: run.repository().context(workflow_error::Artifact2)?.clone(),
            run: run.id().context(workflow_error::Artifact2)?,
            attempt: run.attempt().context(workflow_error::Artifact2)?,
        })
    }
}
#[derive(Debug, Args)]
pub(super) struct Original {
    #[arg(long)]
    pub source_run: RunId,
    #[arg(long)]
    pub source_attempt: RunAttempt,
}
impl Original {
    pub(super) fn identity(&self, repo: &Repository) -> Identity {
        Identity {
            repository: repo.clone(),
            run: self.source_run,
            attempt: self.source_attempt,
        }
    }
}
/// GitHub 工作流与附件均使用短分支名，不能将作业显示名充当分支。
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
#[serde(try_from = "String")]
#[must_use]
pub(crate) struct Branch(String);

impl TryFrom<String> for Branch {
    type Error = GithubError;

    fn try_from(value: String) -> result::Result<Self, Self::Error> {
        if value.starts_with('-')
            || value.ends_with('.')
            || value.contains("..")
            || value.contains("@{")
            || value
                .bytes()
                .any(|b| b.is_ascii_control() || b" ~^:?*[\\".contains(&b))
            || value
                .split('/')
                .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
        {
            return github_error::Mapping2.fail();
        }
        Ok(Self(value))
    }
}

impl FromStr for Branch {
    type Err = GithubError;

    fn from_str(text: &str) -> result::Result<Self, Self::Err> {
        Self::try_from(text.to_owned()).attach()
    }
}

/// 事件由调用方选择。保留 GitHub 的事件名，不将调度策略限定为固定集合。
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "String")]
#[must_use]
pub(crate) struct EventName(String);

impl EventName {
    pub(super) fn is_workflow_run(&self) -> bool {
        self.0 == "workflow_run"
    }
}

impl TryFrom<String> for EventName {
    type Error = GithubError;

    fn try_from(value: String) -> result::Result<Self, Self::Error> {
        if !value.split('_').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        }) {
            return github_error::Mapping2.fail();
        }
        Ok(Self(value))
    }
}

impl FromStr for EventName {
    type Err = GithubError;

    fn from_str(text: &str) -> result::Result<Self, Self::Err> {
        Self::try_from(text.to_owned()).attach()
    }
}

#[derive(Debug, Args)]
pub(super) struct Trust {
    #[arg(long)]
    pub workflow: Workflow,
    #[arg(long)]
    pub branch: Branch,
    #[arg(long, required = true, value_delimiter = ',')]
    pub event: Vec<EventName>,
}
impl Trust {
    pub(super) fn accepts(&self, run: &Execution) -> bool {
        run.trusted(&self.workflow, &self.branch) && self.event.contains(&run.event)
    }
}
impl Execution {
    pub(super) fn trusted(&self, workflow: &Workflow, branch: &Branch) -> bool {
        self.path == workflow.path()
            && self.head_repository.as_ref().is_some_and(|head| {
                head.id == self.repository.id && head.full_name == self.repository.full_name
            })
            && self.head_branch.as_ref() == Some(branch)
            && self.head_sha.len() == 40
            && self
                .head_sha
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }
}

pub(super) fn systems(ctx: &Inputs) -> Result<Vec<SystemArch>> {
    let raw = ctx
        .expect_systems
        .as_deref()
        .context(workflow_error::MissingPlatforms2)?;
    parse_systems(raw).attach()
}

pub(super) fn parse_systems(raw: &str) -> Result<Vec<SystemArch>> {
    let mut set = BTreeSet::new();
    for name in raw.split(',') {
        let system = SystemArch::parse_strict(name).context(workflow_error::Value2)?;
        if system.as_str() != name || !set.insert(system) {
            return workflow_error::DuplicatePlatform2.fail();
        }
    }
    Ok(set.into_iter().collect())
}

pub(super) fn build(prefix: &JobId, system: SystemArch) -> Result<JobId> {
    JobId::try_from(format!("{prefix} {system}")).context(workflow_error::Value2)
}

#[derive(Deserialize)]
struct Page {
    total_count: usize,
    artifacts: Vec<File>,
}
#[derive(Debug, Deserialize)]
struct Owner {
    id: RunId,
    repository_id: NonZeroU64,
    head_repository_id: NonZeroU64,
    head_branch: Branch,
    head_sha: String,
}
#[derive(Debug, Deserialize)]
pub(super) struct File {
    pub id: NonZeroU64,
    pub name: String,
    expired: bool,
    size_in_bytes: u64,
    workflow_run: Option<Owner>,
}
impl File {
    pub(super) fn available(&self) -> bool {
        !self.expired && self.size_in_bytes > 0
    }
}
#[derive(Deserialize)]
pub(super) struct Annotation {
    pub message: String,
}

impl Reader<'_> {
    pub(super) fn followup(&self, name: &str) -> Result<Execution> {
        let bytes = self
            .pages(&format!("actions/artifacts?name={name}&per_page=100"))
            .attach()?;
        let pages: Vec<Page> = from_slice(&bytes).context(workflow_error::Decode2)?;
        page_count(&pages, |p| (p.total_count, p.artifacts.len())).attach()?;
        let mut items = pages.into_iter().flat_map(|p| p.artifacts);
        let item = items
            .next()
            .context(github_error::Missing2 {
                name: name.to_owned(),
            })
            .context(workflow_error::Github2)?;
        if items.next().is_some() || item.name != name {
            return github_error::Duplicate2
                .fail()
                .context(workflow_error::Github2);
        }
        if !item.available() {
            return github_error::Missing2 {
                name: name.to_owned(),
            }
            .fail()
            .context(workflow_error::Github2);
        }
        let id = item
            .workflow_run
            .context(github_error::Origin2)
            .context(workflow_error::Github2)?
            .id;
        let run = self.run(id).attach()?;
        if !self
            .files(&run)
            .attach()?
            .iter()
            .any(|f| f.name == name && f.available() && f.id == item.id)
        {
            return github_error::Origin2
                .fail()
                .context(workflow_error::Github2);
        }
        Ok(run)
    }

    pub(super) fn annotations(&self, id: NonZeroU64) -> Result<Vec<Annotation>> {
        let bytes = self
            .pages(&format!("check-runs/{id}/annotations?per_page=100"))
            .attach()?;
        let pages: Vec<Vec<Annotation>> = from_slice(&bytes).context(workflow_error::Decode2)?;
        if pages.is_empty() {
            return github_error::IncompleteHistory2
                .fail()
                .context(workflow_error::Github2);
        }
        Ok(pages.into_iter().flatten().collect())
    }

    pub(super) fn files(&self, run: &Execution) -> Result<Vec<File>> {
        let bytes = self
            .pages(&format!("actions/runs/{}/artifacts?per_page=100", run.id))
            .attach()?;
        let pages: Vec<Page> = from_slice(&bytes).context(workflow_error::Decode2)?;
        page_count(&pages, |p| (p.total_count, p.artifacts.len())).attach()?;
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut files = Vec::new();
        for f in pages.into_iter().flat_map(|p| p.artifacts) {
            if !ids.insert(f.id)
                || !names.insert(f.name.clone())
                || f.name.trim().is_empty()
                || !f.workflow_run.as_ref().is_some_and(|o| {
                    o.id == run.id
                        && o.repository_id == run.repository.id
                        && run
                            .head_repository
                            .as_ref()
                            .is_some_and(|r| r.id == o.head_repository_id)
                        && Some(&o.head_branch) == run.head_branch.as_ref()
                        && o.head_sha == run.head_sha
                })
            {
                return github_error::Origin2
                    .fail()
                    .context(workflow_error::Github2);
            }
            files.push(f);
        }
        Ok(files)
    }

    pub(super) fn download(&self, run: RunId, name: &str) -> Result<TempDir> {
        let dir = tempdir().context(workflow_error::Io2)?;
        request(
            github(self.token)
                .args([
                    "run",
                    "download",
                    &run.to_string(),
                    "--repo",
                    self.repo.as_str(),
                    "--name",
                    name,
                ])
                .current_dir(dir.path()),
        )
        .attach()?;
        Ok(dir)
    }
}

#[derive(Debug, Args)]
pub(super) struct Destination {
    #[arg(long)]
    pub output: PathBuf,
    #[arg(long)]
    pub summary: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::{Branch, EventName, from_slice};

    #[test]
    fn trust_inputs_and_github_identities_share_the_same_constraints() {
        let branch = "release/测试-1".parse::<Branch>().unwrap();
        assert_eq!(
            branch,
            from_slice::<Branch>("\"release/测试-1\"".as_bytes()).unwrap()
        );
        for name in [
            "",
            "a b",
            "a..b",
            "other/.hidden",
            "foo.lock",
            "x//y",
            "a@{1}",
            "a\\b",
        ] {
            assert!(name.parse::<Branch>().is_err(), "{name}");
        }
        let event = "workflow_run".parse::<EventName>().unwrap();
        assert!(event.is_workflow_run());
        assert_eq!(
            event,
            from_slice::<EventName>(br#""workflow_run""#).unwrap()
        );
        for name in [
            "",
            "workflow run",
            "_",
            "release/main",
            "push,workflow_run",
            "PUSH",
        ] {
            assert!(name.parse::<EventName>().is_err(), "{name}");
        }
    }
}
