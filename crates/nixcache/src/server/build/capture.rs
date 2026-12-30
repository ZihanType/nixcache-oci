//! 收尾只接受原登记图的构建结果。报告、磁盘明细和钩子都不能单独授予签名权限。
use crate::nix::diagnostic::{Decision, Stage};
use crate::server::{
    ServerCause,
    error::{BuildKind, ProxyKind},
};
use error2::prelude::*;
use nixcache_core::{Repository, Timestamp};
use std::{
    collections::{HashMap, HashSet},
    fs::{read, read_to_string, write},
    io::Write,
    mem::take,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use futures_util::{
    StreamExt,
    stream::{self, FuturesUnordered},
};
use nixcache_core::json::from_slice;
use nixcache_core::{
    BuildReceipt, NarDigest, PathOutcome, RunAttempt, RunId, StoreHash, StorePath, SystemArch,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use serde_json::to_vec;
use tempfile::tempdir;
use time::UtcDateTime;
use tokio::{io::AsyncReadExt, net::UnixStream, process::Command, time::timeout};

use super::{
    super::live::Evidence,
    BuildError, CAPTURE, Failures as ProxyFailures, Graph, LiveIndex, ProxyError, Uploader,
    checked,
    graph::{Role, Selection},
    order::{Order, Ready},
    stream::Summary,
    upload::{
        ArchiveSize::{self, Large, Small},
        Prepared,
    },
};
use crate::{
    artifact::private_file,
    inputs::Inputs,
    nix::{
        ClosureEngine, NixCli, STORE_PATH_BATCH_SIZE,
        diagnostic::{Cause, Failures, Group},
        exporter::ExportPhase,
        filter::NixPathInfoItem,
    },
    receipt::{Capture, CaptureMode, Submission, content, official_signature, verify_private},
};

fn save(path: &Path, bytes: &[u8]) -> Result<(), ProxyError> {
    private_file(path)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(ProxyError::Io)
}

// 状态 1 表示已生成完整回执，2 表示失败图没有已实现的产物，其余情况一律失败。
pub async fn capture(
    dir: &Path,
    report: &Path,
    output: &Path,
    system: SystemArch,
    repo: &Repository,
    ctx: &Inputs,
) -> Result<(), ProxyError> {
    let (Some(input), Some(run), Some(attempt)) = (ctx.input()?, ctx.run_id, ctx.run_attempt)
    else {
        return Err(BuildError::MissingIdentity.into());
    };
    if output.exists() {
        return Err(BuildError::OutputExists.into());
    }
    let hook = PathBuf::from(read_to_string(dir.join("hook"))?);
    save(&dir.join("report.json"), &read(report)?)?;
    let mut socket = UnixStream::connect(hook.with_file_name(CAPTURE)).await?;
    // 包含排空和全部漏传归档，沿用整轮汇总作业的 90 分钟上限。
    match timeout(Duration::from_mins(90), socket.read_u8()).await?? {
        1 => {
            let bytes = read(dir.join("receipt.json"))?;
            let submission: Submission = from_slice(&bytes).attach()?;
            let receipt = &submission.receipt;
            let origin = &receipt.origin;
            if receipt.system != system
                || &receipt.repo != repo
                || origin.run_id != run
                || origin.run_attempt != attempt
                || submission.capture.input.as_ref() != Some(&input)
                || submission.capture.attempt != Some(attempt)
            {
                return Err(BuildError::CaptureIdentity.into());
            }
            save(output, &bytes)
        }
        2 => {
            save(&dir.join("empty"), b"empty\n")?;
            println!("本平台没有可发布的构建产物");
            Ok(())
        }
        status => Err(BuildError::Status(status).into()),
    }
}

async fn probe(
    system: SystemArch,
    run: RunId,
    attempt: RunAttempt,
) -> Result<StorePath, ProxyError> {
    // 保留平台与轮次，另加每次捕获独立的 256 位随机值，供迁移端验证确实读到了探针。
    // 随机值只写入探针正文，不能进入回执或日志。
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| BuildError::Entropy)?;
    let nonce: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let dir = tempdir()?;
    let file = dir.path().join("nixcache-probe");
    save(
        &file,
        format!("{system} {run}.{attempt}\n{nonce}\n").as_bytes(),
    )?;
    let result = checked(Command::new("nix-store").arg("--add").arg(file)).await?;
    let path = str::from_utf8(&result.stdout)?.trim();
    Ok(StorePath::parse(path).attach()?)
}

// 每个已选输出只展开一次。仅从本机 Store 读取已登记的路径，沿其 Nix 引用边继续。
async fn closure(
    mut pending: Vec<StorePath>,
    failures: &Failures,
) -> Result<Vec<NixPathInfoItem>, ProxyError> {
    let mut paths = HashMap::new();
    while !pending.is_empty() {
        pending.sort_unstable();
        pending.dedup();
        let mut batches = pending
            .chunks(STORE_PATH_BATCH_SIZE)
            .rev()
            .collect::<Vec<_>>();
        let mut items = Vec::with_capacity(pending.len());
        let mut errors = Vec::new();
        while let Some(batch) = batches.pop() {
            match NixCli.local_path_infos(batch).await {
                Ok(rows) if rows.iter().map(|row| &row.path).eq(batch) => items.extend(rows),
                Err(_) if batch.len() > 1 => {
                    // path-info 对同批引用环无法拓扑排序。只拆失败批，保留其他批的结果。
                    let (left, right) = batch.split_at(batch.len().div_euclid(2));
                    batches.extend([right, left]);
                }
                // 收集独立批次的全部失败。缺项或单条查询失败都不能继续签发回执。
                Err(error) => {
                    failures.record(
                        ExportPhase::Final,
                        0,
                        Decision::Failed,
                        Cause::path_info(&batch[0], &error),
                        &batch[0],
                    );
                    errors.push(ProxyError::from(error));
                }
                Ok(_) => {
                    for path in batch {
                        failures.record(
                            ExportPhase::Final,
                            0,
                            Decision::Failed,
                            Cause::new(Stage::PathInfo, ServerCause::UnexpectedPaths),
                            path,
                        );
                    }
                    errors.push(BuildError::UnexpectedPaths.into());
                }
            }
        }
        pending.clear();
        for item in items {
            if let Err(error) = content(&item) {
                failures.record(
                    ExportPhase::Final,
                    0,
                    Decision::Failed,
                    Cause::project(Stage::PathInfo, &error),
                    &item.path,
                );
                errors.push(ProxyError::from(error));
                continue;
            }
            pending.extend(item.references.iter().cloned());
            paths.insert(item.path.clone(), item);
        }
        ProxyFailures::check(errors)?;
        pending.retain(|path| !paths.contains_key(path));
    }
    let mut items = paths.into_values().collect::<Vec<_>>();
    items.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(items)
}

#[derive(Serialize)]
struct Delivery {
    archive: NarDigest,
    stored: Option<u64>,
    verified: bool,
    covered: bool,
    served: bool,
}

// 私有诊断中的样本只进入加密附件，授权和回执均不读取此文件。
#[derive(Default, Serialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
enum CaptureStage {
    #[default]
    Scope,
    Reuse,
    Reconcile,
    Rejected,
    Closure,
    Probe,
    Runtime,
    Outcomes,
    Receipt,
    Validate,
    Save,
    Complete,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Failure {
    stage: CaptureStage,
    drain_ms: u128,
    scope_ms: u128,
    closure_ms: u128,
    selected: usize,
    outside: usize,
    failed: usize,
    unproven: usize,
    official_lookups: Vec<StorePath>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sibling_candidates: Vec<StorePath>,
    missing: usize,
    rejected: usize,
    errors: Vec<Group>,
    causes: Vec<CaptureCause>,
    blocked: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    followup: Option<CaptureStage>,
}

// 捕获请求失败可正常结束代理会话。逐项记录经过筛选的类别，不输出外部错误文本。
#[derive(Serialize)]
enum CaptureCause {
    Build(BuildKind),
    Command { exit_code: Option<i32> },
    Index(ServerCause),
    Project(Cause),
    Proxy(ProxyKind),
}

impl Failure {
    fn record(&mut self, error: &ProxyError) {
        self.causes.push(match error {
            ProxyError::Multiple(errors) => {
                for item in errors.iter() {
                    self.record(item);
                }
                return;
            }
            ProxyError::Build(BuildError::Command { status, .. }) => CaptureCause::Command {
                exit_code: status.code(),
            },
            ProxyError::Build(error) => CaptureCause::Build(error.into()),
            ProxyError::Index(error) => CaptureCause::Index(error.variant()),
            ProxyError::Project(error) => {
                let stage = match self.followup.unwrap_or(self.stage) {
                    CaptureStage::Scope | CaptureStage::Closure => Stage::PathInfo,
                    CaptureStage::Reuse => Stage::Reuse,
                    CaptureStage::Reconcile | CaptureStage::Rejected => Stage::Evidence,
                    CaptureStage::Probe => Stage::ValidateProbe,
                    CaptureStage::Runtime | CaptureStage::Validate => Stage::Validate,
                    CaptureStage::Outcomes
                    | CaptureStage::Receipt
                    | CaptureStage::Save
                    | CaptureStage::Complete => Stage::Receipt,
                };
                CaptureCause::Project(Cause::project(stage, error))
            }
            ProxyError::Logout(_)
            | ProxyError::RelativePartialDir
            | ProxyError::MissingDiskSettings
            | ProxyError::UnexpectedDiskSettings
            | ProxyError::PersonalAddress
            | ProxyError::DuplicateStdin
            | ProxyError::SessionFile(_)
            | ProxyError::ReadyFile(_)
            | ProxyError::Revoked
            | ProxyError::Home
            | ProxyError::Directory(_)
            | ProxyError::Clear(_)
            | ProxyError::Busy(_)
            | ProxyError::NonInteractive(_)
            | ProxyError::Credentials(_)
            | ProxyError::Token
            | ProxyError::Terminal
            | ProxyError::ReadSecret(_)
            | ProxyError::Revoke(_)
            | ProxyError::DeleteSecret(_)
            | ProxyError::ReadBack
            | ProxyError::Io(_)
            | ProxyError::Timeout(_)
            | ProxyError::Clock(_)
            | ProxyError::Join(_)
            | ProxyError::Encoding(_)
            | ProxyError::Json(_)
            | ProxyError::Encode(_)
            | ProxyError::Core(_)
            | ProxyError::Input(_)
            | ProxyError::Cli(_)
            | ProxyError::Oci(_)
            | ProxyError::Upstream(_)
            | ProxyError::Bind(_)
            | ProxyError::AddrParse(_)
            | ProxyError::Server(_) => CaptureCause::Proxy(error.into()),
        });
    }

    async fn closure(
        &mut self,
        inputs: Vec<StorePath>,
        failures: &Failures,
    ) -> Result<Vec<NixPathInfoItem>, ProxyError> {
        let start = Instant::now();
        let paths = closure(inputs, failures).await;
        self.closure_ms = start.elapsed().as_millis();
        let paths = paths?;
        // 完整闭包可用后才知道受阻范围。查询失败必须保留未知，不能误报为零。
        self.blocked = Some(0);
        Ok(paths)
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Reconciliation {
    scope_ms: u128,
    closure_ms: u128,
    reconcile_ms: u128,
    memory: Vec<StoreHash>,
    remote: Vec<StoreHash>,
    fallback: Vec<StoreHash>,
    official_lookups: Vec<StoreHash>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sibling_candidates: Vec<StoreHash>,
}

// 拒绝沿反向引用传播。已上传的引用方和引用环也算受阻，每条路径只计一次。
fn affected(paths: &[NixPathInfoItem], mut blocked: HashSet<StorePath>) -> HashSet<StorePath> {
    if blocked.is_empty() {
        return blocked;
    }
    let mut parents = HashMap::<_, Vec<_>>::new();
    for item in paths {
        for dependency in &item.references {
            parents.entry(dependency).or_default().push(&item.path);
        }
    }
    let mut queue = blocked.iter().cloned().collect::<Vec<_>>();
    while let Some(path) = queue.pop() {
        if let Some(users) = parents.get(&path) {
            for &user in users {
                if blocked.insert(user.to_owned()) {
                    queue.push(user.to_owned());
                }
            }
        }
    }
    blocked
}

// 只复用与本机完整指纹一致的候选。已失效的复用记录必须重新取证。
// 新上传尚未进生产索引，可以直接沿用已经回读的清单。
async fn reuse<'a>(
    paths: impl Iterator<Item = &'a NixPathInfoItem>,
    summary: &mut Summary,
    index: &LiveIndex,
    report: &mut Reconciliation,
    failures: &Failures,
) -> Result<HashMap<StorePath, Prepared>, ProxyError> {
    index.refresh_for(ExportPhase::Final).await?;
    let mut states = HashMap::new();
    for item in paths {
        let hash = item.store_hash().clone();
        let expected = content(item)?;
        let evidence = index.evidence(&hash).inspect_err(|&error| {
            failures.record(
                ExportPhase::Final,
                0,
                Decision::Failed,
                Cause::reuse(error.variant()),
                &item.path,
            );
        })?;
        let previous = summary.attempts.remove(&item.path);
        let mut conflict = |reason, size| {
            let cause = Cause::reuse(reason).sizes(size, item.nar_size.get());
            failures.record(ExportPhase::Final, 0, Decision::Reject, cause, &item.path);
            summary.rejected_paths.insert(item.path.clone());
        };
        let current = match &evidence {
            Some(Evidence::Private(entry)) if LiveIndex::matches(entry, &expected) => Some(entry),
            Some(Evidence::Official(proof))
                if proof
                    .verify()
                    .is_some_and(|(h, msg)| h == hash && msg == expected) =>
            {
                None
            }
            Some(Evidence::Isolated) | None => None,
            Some(Evidence::Private(entry)) => {
                conflict(ServerCause::PrivateConflict, entry.nar_size.get());
                continue;
            }
            Some(Evidence::Official(proof)) => {
                conflict(ServerCause::OfficialConflict, proof.nar_size.get());
                continue;
            }
        };
        if let Some(Some(state)) = previous {
            let valid = match &state {
                Prepared::Private {
                    candidate: stored, ..
                } => {
                    LiveIndex::matches(&stored.entry, &expected)
                        && (stored.staged
                            || current.map(|entry| entry.as_ref()) == Some(&stored.entry))
                }
                Prepared::Official { proof, .. } => {
                    matches!(evidence, Some(Evidence::Official(_)) | None)
                        && proof
                            .verify()
                            .is_some_and(|(h, msg)| h == hash && msg == expected)
                }
            };
            if valid {
                states.insert(item.path.clone(), state);
                report.memory.push(hash);
                continue;
            }
        }
        if !matches!(evidence, Some(Evidence::Isolated))
            && (evidence.is_some() || official_signature(&expected, &item.signatures).is_some())
        {
            report.memory.push(hash);
        } else {
            report.fallback.push(hash);
        }
    }
    let mut unexpected = false;
    for (path, _) in summary.attempts.iter().filter(|(_, state)| state.is_some()) {
        failures.record(
            ExportPhase::Final,
            0,
            Decision::Reject,
            Cause::reuse(ServerCause::UnexpectedCandidate),
            path,
        );
        unexpected = true;
    }
    if unexpected {
        return Err(BuildError::UnexpectedCandidate.into());
    }
    Ok(states)
}

async fn reconcile_all(
    capture: &Capture,
    selection: &Selection,
    uploader: &Uploader,
    summary: &mut Summary,
    index: &LiveIndex,
    dir: &Path,
    failure: &mut Failure,
) -> Result<HashMap<StorePath, Prepared>, ProxyError> {
    failure.stage = CaptureStage::Reuse;
    let mut report = Reconciliation {
        scope_ms: failure.scope_ms,
        closure_ms: failure.closure_ms,
        ..Default::default()
    };
    let start = Instant::now();
    // 受阻的已选输出仍能证明它实际引用了哪些同派生输出。归属和调度共用完整闭包，
    // 拒绝只限制可复用和可调度的路径，不能裁掉独立依赖的引用证据。
    let paths = &capture.paths;
    let mut order = Order::new(paths)?;
    let roles = paths
        .iter()
        .enumerate()
        .map(|(id, item)| selection.role(&item.path, |output| order.reaches(output, id)))
        .collect::<Vec<_>>();
    let mut blocked = affected(paths, take(&mut summary.rejected_paths));
    if !blocked.is_empty() {
        // 排除后台已核实的受阻引用方，其他越界成功项仍由复用检查拒绝。
        summary.attempts.retain(|path, _| !blocked.contains(path));
        failure.blocked = Some(blocked.len());
    }
    let eligible = paths.iter().filter(|item| !blocked.contains(&item.path));
    let mut states = reuse(eligible, summary, index, &mut report, &uploader.failures).await?;
    // 收尾才发现的同路径冲突也要排除全部引用方。失败平台无需上传临时探针。
    let conflict = !summary.rejected_paths.is_empty();
    if conflict {
        blocked.extend(affected(paths, take(&mut summary.rejected_paths)));
        failure.blocked = Some(blocked.len());
        blocked.extend(capture.probe.iter().cloned());
        states.retain(|path, _| !blocked.contains(path));
    }
    failure.stage = CaptureStage::Reconcile;
    let mut failed = HashSet::new();
    for (item, &role) in paths.iter().zip(&roles) {
        if !blocked.contains(&item.path) {
            failure.selected = failure
                .selected
                .checked_add(1)
                .ok_or(BuildError::CountOverflow)?;
            failure.outside = failure
                .outside
                .checked_add(usize::from(role == Role::Outside))
                .ok_or(BuildError::CountOverflow)?;
        }
    }
    // 与后台相同，独立保留大归档传输槽。异常依赖不解锁其引用方，独立分支可继续。
    let (mut small, mut large) = (Ready::default(), Ready::default());
    let (mut checking, mut resolving) = (FuturesUnordered::new(), FuturesUnordered::new());
    let roles = &roles;
    let run = |id: usize| async move {
        let item = &paths[id];
        (
            id,
            uploader.prepare(item, roles[id], ExportPhase::Final).await,
        )
    };
    loop {
        while let Some(id) = order.next() {
            if blocked.contains(&paths[id].path) {
                continue;
            }
            if states.contains_key(&paths[id].path) {
                order.complete(id)?;
            } else {
                match ArchiveSize::of(&paths[id]) {
                    Large => large.push(&order, id),
                    Small => small.push(&order, id),
                }
            }
        }
        while checking.len() < Small.concurrency()
            && let Some(id) = small.pop()
        {
            checking.push(run(id));
        }
        while resolving.len() < Large.concurrency()
            && let Some(id) = large.pop()
        {
            resolving.push(run(id));
        }
        let Some((id, result)) = stream::select(&mut checking, &mut resolving).next().await else {
            break;
        };
        let item = &paths[id];
        let Ok(state) = result else {
            failure.failed = failure
                .failed
                .checked_add(1)
                .ok_or(BuildError::CountOverflow)?;
            failed.insert(item.path.clone());
            if roles[id] == Role::Outside {
                failure.unproven = failure
                    .unproven
                    .checked_add(1)
                    .ok_or(BuildError::CountOverflow)?;
            }
            continue;
        };
        order.complete(id)?;
        match &state {
            Prepared::Private { candidate, .. } if candidate.staged => {
                let hash = item.store_hash().clone();
                if roles[id] == Role::Sibling {
                    failure.sibling_candidates.push(item.path.clone());
                    report.sibling_candidates.push(hash.clone());
                }
                report.remote.push(hash);
            }
            Prepared::Official { queried: true, .. } => {
                // 失败平台没有回执可供对照，需要留下这次实际补齐的依赖全名。
                failure.official_lookups.push(item.path.clone());
                let hash = item.store_hash().clone();
                report.official_lookups.push(hash.clone());
                report.remote.push(hash);
            }
            Prepared::Private { .. } | Prepared::Official { queried: false, .. } => {}
        }
        states.insert(item.path.clone(), state);
    }
    report.reconcile_ms = start.elapsed().as_millis();
    if states.len() != failure.selected {
        // states 含预先复用的后台结果。失败的依赖也会阻断这些已上传的引用方。
        failure.missing = affected(paths, failed).difference(&blocked).count();
        return Err(BuildError::Incomplete.into());
    }
    if conflict {
        failure.stage = CaptureStage::Reuse;
        return Err(BuildError::Conflict.into());
    }
    // 观测失败不影响回执。仅在受保护的会话目录记录去重范围。
    if let Ok(bytes) = to_vec(&report) {
        let _ = save(&dir.join("reconciliation.json"), &bytes);
    }
    Ok(states)
}

fn collect_outcomes(
    capture: &mut Capture,
    mut states: HashMap<StorePath, Prepared>,
    index: &LiveIndex,
    dir: &Path,
) -> Result<HashMap<StoreHash, PathOutcome>, ProxyError> {
    let mut baseline = HashMap::new();
    let mut outcomes = HashMap::new();
    for item in &mut capture.paths {
        let hash = item.store_hash().clone();
        let state = states
            .remove(&item.path)
            .ok_or(BuildError::MissingOutcome)?;
        let outcome = match state {
            Prepared::Official { proof, .. } => {
                item.set_signatures(vec![proof.signature.clone()]);
                PathOutcome::Official
            }
            Prepared::Private {
                candidate: stored,
                sent,
            } => {
                let expected = content(item)?;
                let covered = index.covered(&hash, &expected);
                baseline.insert(
                    hash.clone(),
                    Delivery {
                        archive: stored.entry.nar_digest.clone(),
                        stored: stored.entry.narinfo_meta.file_size.map(|size| size.get()),
                        verified: verify_private(item, &index.key).is_ok(),
                        covered,
                        served: index.delivered(&hash, &stored.entry),
                    },
                );
                let outcome = if sent {
                    PathOutcome::Uploaded(Box::new(stored.entry.clone()))
                } else {
                    PathOutcome::Reused
                };
                capture.private.insert(hash.clone(), *stored);
                outcome
            }
        };
        if outcomes.insert(hash, outcome).is_some() {
            return Err(BuildError::DuplicateOutcome.into());
        }
    }
    if let Ok(bytes) = to_vec(&baseline) {
        let _ = write(dir.join("reused.json"), bytes);
    }
    Ok(outcomes)
}

pub(super) async fn finish(
    dir: &Path,
    graph: &Graph,
    index: &LiveIndex,
    uploader: &Uploader,
    summary: Summary,
) -> Result<u8, ProxyError> {
    let mut failure = Failure {
        stage: CaptureStage::Scope,
        drain_ms: summary.finished_at_ms.saturating_sub(summary.started_at_ms),
        rejected: summary.rejected,
        ..Default::default()
    };
    let error = match complete(dir, graph, index, uploader, summary, &mut failure).await {
        Ok(status) => return Ok(status),
        Err(error) => error,
    };
    failure.errors = uploader.failures.drain();
    failure.record(&error);
    to_vec(&failure)
        .map_err(ProxyError::Encode)
        .and_then(|bytes| save(&dir.join("capture-failure.json"), &bytes))
        .map_err(|saving| ProxyFailures::pair(error, saving))?;
    // 代理已保存每项失败，交由 capture 命令向调用方报告本次请求失败。
    Ok(0)
}

async fn complete(
    dir: &Path,
    graph: &Graph,
    index: &LiveIndex,
    uploader: &Uploader,
    mut summary: Summary,
    failure: &mut Failure,
) -> Result<u8, ProxyError> {
    let start = Instant::now();
    let scope = graph.scope(&read(dir.join("report.json"))?).await?;
    failure.scope_ms = start.elapsed().as_millis();
    failure.stage = CaptureStage::Rejected;
    // 收尾候选不参与扩展起点。先查选定输入与已实现输出，取得实际引用后才核实同派生关系。
    let mut selection = scope.selection;
    let mut inputs = selection.paths.iter().cloned().collect::<Vec<_>>();
    if !summary.rejected_paths.is_empty() {
        // 永久拒绝向引用方传播。其余路径仍可补漏，无需探针，也不能签发完整回执。
        failure.followup = Some(CaptureStage::Closure);
        let paths = failure.closure(inputs, &uploader.failures).await?;
        let followup = reconcile_all(
            &Capture {
                paths,
                ..Default::default()
            },
            &selection,
            uploader,
            &mut summary,
            index,
            dir,
            failure,
        )
        .await;
        let stop = if followup.is_ok() {
            CaptureStage::Complete
        } else {
            failure.stage
        };
        failure.followup = Some(stop);
        failure.stage = CaptureStage::Rejected;
        let rejected = BuildError::Rejected.into();
        return Err(match followup {
            Ok(_) => rejected,
            Err(other) => ProxyFailures::pair(rejected, other),
        });
    }
    if inputs.is_empty() && scope.partial.is_some() {
        // 空捕获也必须确认生产视图可读，不能掩盖本轮发生的授权或完整性错误。
        failure.stage = CaptureStage::Reuse;
        index.refresh_for(ExportPhase::Final).await?;
        if !index
            .build_health
            .as_ref()
            .is_some_and(|health| health.status().0)
        {
            return Err(BuildError::Unhealthy.into());
        }
        return Ok(2);
    }
    failure.stage = CaptureStage::Probe;
    let run = uploader.origin.run_id;
    let attempt = uploader.origin.run_attempt;
    let system = uploader.system;
    let probe = probe(system, run, attempt).await?;
    if !selection.paths.insert(probe.clone()) {
        return Err(BuildError::ProbeCollision.into());
    }
    inputs.push(probe.clone());
    failure.stage = CaptureStage::Closure;
    let paths = failure.closure(inputs, &uploader.failures).await?;
    failure.stage = CaptureStage::Runtime;
    let items: HashMap<_, _> = paths.iter().map(|p| (&p.path, p)).collect();
    let mut runtime = HashSet::new();
    let mut pending = scope.roots.iter().collect::<Vec<_>>();
    while let Some(path) = pending.pop() {
        if runtime.insert(path.to_owned()) {
            pending.extend(
                items
                    .get(path)
                    .ok_or(BuildError::RuntimeClosure)?
                    .references
                    .iter(),
            );
        }
    }
    let mut runtime = runtime.into_iter().collect::<Vec<_>>();
    runtime.sort_unstable();
    let active = ClosureEngine::extract_gc_roots(paths.iter().map(|p| &p.path));
    let mut capture = Capture {
        build_json_mode: CaptureMode::BuildClosure,
        partial: scope.partial,
        input: Some(uploader.input.clone()),
        attempt: Some(attempt),
        roots: scope.roots,
        paths,
        runtime,
        probe: Some(probe),
        ..Default::default()
    };
    let invalid = |stage, error| {
        uploader.failures.record(
            ExportPhase::Final,
            0,
            Decision::Failed,
            Cause::project(stage, &error),
            "",
        );
        ProxyError::from(error)
    };
    capture
        .validate_probe()
        .map_err(|e| invalid(Stage::ValidateProbe, e))?;
    let states = reconcile_all(
        &capture,
        &selection,
        uploader,
        &mut summary,
        index,
        dir,
        failure,
    )
    .await?;
    failure.stage = CaptureStage::Outcomes;
    let outcomes = collect_outcomes(&mut capture, states, index, dir)?;
    failure.stage = CaptureStage::Receipt;
    let receipt = BuildReceipt::new(
        system,
        uploader.repo.clone(),
        Timestamp::seconds(UtcDateTime::now()).map_err(|e| invalid(Stage::Receipt, e.into()))?,
        Some(index.key.clone()),
        outcomes,
        active,
        uploader.origin.clone(),
    )
    .map_err(|e| invalid(Stage::Receipt, e.into()))?;
    failure.stage = CaptureStage::Validate;
    let submission = Submission::try_new(receipt, capture, &index.key)
        .map_err(|e| invalid(Stage::Validate, e))?;
    failure.stage = CaptureStage::Save;
    save(&dir.join("receipt.json"), &to_vec(&submission)?)?;
    Ok(1)
}
