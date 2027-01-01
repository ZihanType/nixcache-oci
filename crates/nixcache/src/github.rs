//! 调用方选择策略和调度，工具核对来源、交付证据。领取依赖原件和签名账本，派发只使用 Actions 权限。
mod ci;
mod facts;
pub use ci::Ci;
pub(crate) mod history;
pub(crate) mod inputs;
mod publication;
mod retry;
mod source;
mod timing;
mod upgrade;
pub use inputs::{Collect, DownloadInputs};
pub(crate) use inputs::{download_sample, snapshot};

use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::Write,
    num::NonZeroU64,
    path::Path,
    process::{Command, ExitStatus},
    result,
};

use error2::prelude::*;
use nixcache_core::{
    Repository, RunAttempt, RunId, SnapshotRetry, diagnostic, json::from_slice, public_notice,
    public_warning,
};
use nixcache_ghcr::roles::Repair;
use serde::{Deserialize, Serialize};
use serde_json::to_string;
use serde_saphyr::DeserializeError;
use tempfile::tempdir;

use crate::{
    artifact::Run,
    diagnostic::render,
    error::CommandStderr,
    inputs::Inputs,
    options::args::auth::github,
    production::publication_time,
    registry::Access,
    snapshot::repair::{self, Mode},
    workflow::{WorkflowError, workflow_error},
};

type Result<T> = result::Result<T, WorkflowError>;

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum GithubError {
    #[error2(display("构建准备命令 {program} 失败，退出状态 {status}"))]
    Source {
        program: &'static str,
        status: ExitStatus,
        stderr: CommandStderr,
        backtrace: Backtrace,
    },
    #[error2(display("输入、锁文件或目标与本轮登记不符"))]
    Inputs { backtrace: Backtrace },
    #[error2(display("缺少作业或阶段计时"))]
    Timing { backtrace: Backtrace },
    #[error2(display("缺少所需的工作流附件 {name}"))]
    Missing { name: String, backtrace: Backtrace },
    #[error2(display("工作流文件名、作业映射或时间无效"))]
    Mapping { backtrace: Backtrace },
    #[error2(display("原提交中的工作流定义无效"))]
    WorkflowDefinition {
        source: Box<DeserializeError>,
        backtrace: Backtrace,
    },
    #[error2(display("当前运行或附件身份不匹配"))]
    Origin { backtrace: Backtrace },
    #[error2(display("工作流核查未通过或证据不全"))]
    Evidence { backtrace: Backtrace },
    #[error2(display("附件或作业列表不完整，禁止重复提交"))]
    IncompleteHistory { backtrace: Backtrace },
    #[error2(display("无法确认先前发布停在提交之前，禁止重复提交"))]
    UncertainPublication { backtrace: Backtrace },
    #[error2(display("GitHub 操作失败，退出状态 {status}"))]
    Exit {
        status: ExitStatus,
        stderr: CommandStderr,
        backtrace: Backtrace,
    },
    #[error2(display("调度参数中有重复作业或重复快照"))]
    Duplicate { backtrace: Backtrace },
    #[error2(display("作业身份或状态与原快照不符"))]
    Job { backtrace: Backtrace },
    #[error2(display("有复验操作未完成，请核对原作业，禁止自动重发"))]
    Incomplete { backtrace: Backtrace },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    snapshot: SnapshotRetry,
    job: NonZeroU64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Conclusion {
    Failure,
}

#[derive(Deserialize)]
struct Job {
    id: NonZeroU64,
    run_id: RunId,
    run_attempt: RunAttempt,
    #[serde(rename = "conclusion")]
    _conclusion: Conclusion,
}

fn plans(path: &Path) -> Result<Vec<Plan>> {
    let bytes = fs::read(path).context(workflow_error::Io2)?;
    let items: Vec<Plan> = from_slice(&bytes).context(workflow_error::Decode2)?;
    let mut origins = HashSet::new();
    let mut jobs = HashSet::new();
    for item in &items {
        if !origins.insert((item.snapshot.run(), item.snapshot.round())) || !jobs.insert(item.job) {
            return github_error::Duplicate2
                .fail()
                .context(workflow_error::Github2);
        }
    }
    Ok(items)
}

pub(crate) fn request(command: &mut Command) -> Result<Vec<u8>> {
    let output = command.output().context(workflow_error::Io2)?;
    if !output.status.success() {
        return github_error::Exit2 {
            status: output.status,
            stderr: CommandStderr::from(output.stderr),
        }
        .fail()
        .context(workflow_error::Github2);
    }
    Ok(output.stdout)
}

async fn acquire(
    session: &Run<'_>,
    oci: &Access<Repair>,
    token: &str,
    plan: &Plan,
) -> Result<bool> {
    let original = &plan.snapshot;
    let repo = session.repository().context(workflow_error::Artifact2)?;
    let dir = tempdir().context(workflow_error::Io2)?;
    let input = dir.path().join("snapshot.enc");
    let source = tempdir().context(workflow_error::Io2)?;
    for (target, name) in [
        (
            dir.path(),
            format!("nixcache-repair-attempt-{}", original.attempt()),
        ),
        (
            source.path(),
            format!("nixcache-snapshot-attempt-{}", original.round()),
        ),
    ] {
        request(github(token).current_dir(target).args([
            "run",
            "download",
            &original.run().to_string(),
            "--repo",
            repo.as_str(),
            "--name",
            &name,
        ]))
        .attach()?;
    }
    if fs::read(&input).context(workflow_error::Io2)?
        != fs::read(source.path().join("snapshot.enc")).context(workflow_error::Io2)?
    {
        return workflow_error::SnapshotIdentity2.fail();
    }
    repair::confirm(
        session,
        &input,
        &dir.path().join("verify-diagnostic.enc"),
        original.run(),
        original.attempt(),
        Mode::Claim(Some(original)),
        oci,
    )
    .await
    .attach()
}

pub(crate) async fn claim(
    session: &Run<'_>,
    oci: &Access<Repair>,
    token: &str,
    candidates: &Path,
    result: &Path,
) -> Result<()> {
    let items = plans(candidates).attach()?;
    // 在领取前先确认交付目标可打开，失败不得消耗一次性资格。
    let mut out = OpenOptions::new()
        .append(true)
        .open(result)
        .context(workflow_error::Io2)?;
    let mut claimed = Vec::new();
    let mut failed = false;
    for item in items {
        if !item.snapshot.active(publication_time()) {
            continue;
        }
        match acquire(session, oci, token, &item).await.attach() {
            Ok(true) => claimed.push(item),
            Ok(false) => public_notice!("作业 {} 尚未恢复或已领取，跳过复验。", item.job),
            Err(error) => {
                failed = true;
                diagnostic!("复核作业 {} 失败，{}", item.job, render(&error));
                public_warning!("作业 {} 领取未确认，未发出复验请求。", item.job);
            }
        }
    }
    let value = to_string(&claimed).context(workflow_error::Encode2)?;
    writeln!(out, "plans={value}").context(workflow_error::Io2)?;
    if failed {
        return github_error::Incomplete2
            .fail()
            .context(workflow_error::Github2);
    }
    Ok(())
}

fn preflight(repo: &Repository, token: &str, item: &Plan) -> Result<String> {
    let url = format!("repos/{repo}/actions/jobs/{}", item.job);
    let bytes = request(github(token).args(["api", &url])).attach()?;
    let job: Job = from_slice(&bytes).context(workflow_error::Decode2)?;
    if job.id != item.job
        || job.run_id != item.snapshot.run()
        || job.run_attempt != item.snapshot.attempt()
    {
        return github_error::Job2.fail().context(workflow_error::Github2);
    }
    Ok(format!("{url}/rerun"))
}

pub(crate) fn dispatch(ctx: &Inputs, path: &Path, token: &str) -> Result<()> {
    let session = Run::new(ctx, None, None).context(workflow_error::Artifact2)?;
    let repo = session.repository().context(workflow_error::Artifact2)?;
    let mut failed = false;
    for item in plans(path).attach()? {
        if !item.snapshot.active(publication_time()) {
            continue;
        }
        let url = match preflight(repo, token, &item).attach() {
            Ok(url) => url,
            Err(error) => {
                failed = true;
                diagnostic!("派发前查询失败，{}", render(&error));
                public_warning!("作业 {} 查询失败，未发出复验请求。", item.job);
                continue;
            }
        };
        if !item.snapshot.active(publication_time()) {
            continue;
        }
        // POST 只调用一次。客户端失败无法证明服务端未接受。
        match request(github(token).args(["api", &url, "-X", "POST"])).attach() {
            Ok(_) => public_notice!("已申请作业 {} 的复验。", item.job),
            Err(error) => {
                failed = true;
                diagnostic!("无法确认调度，{}", render(&error));
                public_warning!("作业 {} 派发结果未知，请人工核对，禁止自动重发。", item.job);
            }
        }
    }
    if failed {
        return github_error::Incomplete2
            .fail()
            .context(workflow_error::Github2);
    }
    Ok(())
}
