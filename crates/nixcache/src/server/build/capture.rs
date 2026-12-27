//! 收尾只接受原登记图的构建结果。报告、磁盘明细和钩子都不能单独授予签名权限。
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{read, read_to_string, write},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use futures_util::{
    StreamExt,
    stream::{self, FuturesUnordered},
};
use nixcache_core::{
    BuildReceipt, IndexEntry, NarDigest, PathOutcome, StoreHash, SystemArch, timestamp::seconds_z,
    validate_store_path,
};
use serde::Serialize;
use serde_json::to_vec;
use tempfile::tempdir;
use time::UtcDateTime;
use tokio::{io::AsyncReadExt, net::UnixStream, process::Command, time::timeout};

use super::{
    BuildSession, CAPTURE, Graph, LiveIndex, ProxyError, Publisher, checked, order::Order,
    stream::Summary,
};
use crate::{
    artifact::private_file,
    env::Env,
    metadata::{CAPTURE_WINDOW, PUBLICATION_WINDOW},
    nix::{CaptureMode, ClosureEngine, NixCli, STORE_PATH_BATCH_SIZE, filter::NixPathInfoItem},
    publish::{ProofCounts, Publication},
    receipt::{
        Capture, Submission, attempt, content, official_signature, valid_retention, verify_private,
    },
};

fn save(path: &Path, bytes: &[u8]) -> Result<(), ProxyError> {
    private_file(path)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|_| BuildSession)
}

// 状态 1 表示已生成完整回执，2 表示失败图没有已实现的产物，其余情况一律失败。
pub async fn capture(dir: &Path, report: &Path, output: &Path) -> Result<(), ProxyError> {
    if output.exists() {
        return Err(BuildSession);
    }
    let hook = PathBuf::from(read_to_string(dir.join("hook")).map_err(|_| BuildSession)?);
    save(
        &dir.join("report.json"),
        &read(report).map_err(|_| BuildSession)?,
    )?;
    let mut socket = UnixStream::connect(hook.with_file_name(CAPTURE))
        .await
        .map_err(|_| BuildSession)?;
    // 包含排空和全部漏传归档，沿用整轮汇总作业的 90 分钟上限。
    match timeout(Duration::from_mins(90), socket.read_u8()).await {
        Ok(Ok(1)) => save(
            output,
            &read(dir.join("receipt.json")).map_err(|_| BuildSession)?,
        ),
        Ok(Ok(2)) => {
            save(&dir.join("empty"), b"empty\n")?;
            println!("本平台没有可发布的构建产物");
            Ok(())
        }
        _ => Err(BuildSession),
    }
}

async fn probe(system: SystemArch, run: u64, attempt: u64) -> Result<String, ProxyError> {
    // 探针内容仅由本轮可信身份生成，不接受来自工作区的任意文件、路径或符号链接。
    let dir = tempdir().map_err(|_| BuildSession)?;
    let file = dir.path().join("nixcache-probe");
    save(&file, format!("{system} {run}.{attempt}\n").as_bytes())?;
    let result = checked(Command::new("nix-store").arg("--add").arg(file)).await?;
    let path = str::from_utf8(&result.stdout)
        .map_err(|_| BuildSession)?
        .trim();
    validate_store_path(path).map_err(|_| BuildSession)?;
    Ok(path.to_owned())
}

// 每个已选输出只展开一次。仅从本机 Store 读取已登记的路径，沿其 Nix 引用边继续。
async fn closure(mut pending: Vec<String>) -> Result<Vec<NixPathInfoItem>, ProxyError> {
    let mut paths = HashMap::new();
    while !pending.is_empty() {
        pending.sort_unstable();
        pending.dedup();
        let mut batches = pending
            .chunks(STORE_PATH_BATCH_SIZE)
            .rev()
            .collect::<Vec<_>>();
        let mut items = Vec::with_capacity(pending.len());
        while let Some(batch) = batches.pop() {
            match NixCli.local_path_infos(batch).await {
                Ok(rows) if rows.iter().map(|row| &row.path).eq(batch) => items.extend(rows),
                Err(_) if batch.len() > 1 => {
                    // path-info 对同批引用环无法拓扑排序。只拆失败批，保留其他批的结果。
                    let (left, right) = batch.split_at(batch.len() / 2);
                    batches.extend([right, left]);
                }
                // 成功却缺项、错项，或单条查询仍失败，都不能签发不完整的回执。
                _ => return Err(BuildSession),
            }
        }
        pending.clear();
        for item in items {
            content(&item).map_err(|_| BuildSession)?;
            pending.extend(item.references.iter().cloned());
            paths.insert(item.path.clone(), item);
        }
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

async fn reconcile(
    item: &NixPathInfoItem,
    publisher: &Publisher,
    authorized: &HashSet<String>,
    index: &LiveIndex,
) -> Result<(Publication, Option<Box<IndexEntry>>), ProxyError> {
    let (expected, prepared) = if authorized.contains(&item.path) {
        publisher.prepare_item(item.clone(), true).await
    } else if index
        .current(&item.store_hash().ok_or(BuildSession)?)?
        .is_some()
    {
        // 运行闭包里的现有私有路径仅可复用，预检时条目已失效也不得签名。
        publisher.prepare_item(item.clone(), false).await
    } else {
        publisher.prepare_official(item).await
    }
    .map_err(|_| BuildSession)?;
    let uploaded = prepared.uploaded();
    let state = publisher
        .submit(expected, prepared)
        .await
        .map_err(|_| BuildSession)?;
    Ok((state, uploaded))
}

// 失败时仅保留固定阶段名、计数和耗时。授权与回执不读取诊断，也不记录路径或原始错误。
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Failure {
    stage: &'static str,
    drain_ms: u128,
    scope_ms: u128,
    closure_ms: u128,
    selected: usize,
    outside: usize,
    proofs: ProofCounts,
    failed: usize,
    unproven: usize,
    missing: usize,
    pending: usize,
    unmatched_uploads: usize,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Reconciliation {
    scope_ms: u128,
    closure_ms: u128,
    memory: Vec<StoreHash>,
    remote: Vec<StoreHash>,
    fallback: Vec<StoreHash>,
}

// 同步后的私有索引已验签，只需比较完整内容和生产条目。单有索引无法证明本轮
// 登记、受控清单与保留依据。官方路径不在私有索引里，须持有已生效的官方证明。
async fn reuse(
    paths: &[NixPathInfoItem],
    summary: &mut Summary,
    index: &LiveIndex,
    report: &mut Reconciliation,
) -> Result<HashMap<String, Publication>, ProxyError> {
    index.refresh().await?;
    let mut states = HashMap::new();
    for item in paths {
        let hash = item.store_hash().ok_or(BuildSession)?;
        let expected = content(item).map_err(|_| BuildSession)?;
        let current = index.current(&hash)?;
        let known = current
            .as_ref()
            .is_some_and(|entry| LiveIndex::matches(entry, &expected));
        let attempt = summary.attempts.remove(&item.path);
        if let Some(Some(state)) = attempt {
            let matches = match &state {
                Publication::Published(stored) => {
                    known && current.as_deref() == Some(&stored.entry) && valid_retention(stored)
                }
                Publication::Official(proof) => {
                    current.is_none()
                        && proof
                            .verify()
                            .is_some_and(|(_, message)| message == expected)
                }
                Publication::Pending(_) => false,
            };
            if matches {
                states.insert(item.path.clone(), state);
                report.memory.push(hash);
                continue;
            }
        } else if attempt.is_none() && known {
            report.remote.push(hash);
            continue;
        }
        report.fallback.push(hash.clone());
        report.remote.push(hash);
    }
    Ok(states)
}

// 本机或补证获得的官方签名只能改变调度位置。私有条目失效时仍由补漏队列
// 处理，所有路径继续按实际依赖顺序进入原授权分支，逐项核对和提交。
fn check_as_reuse(
    item: &NixPathInfoItem,
    index: &LiveIndex,
    fallback: &HashSet<&StoreHash>,
) -> Result<bool, ProxyError> {
    let hash = item.store_hash().ok_or(BuildSession)?;
    if !fallback.contains(&hash) {
        return Ok(true);
    }
    if index.current(&hash)?.is_some() {
        return Ok(false);
    }
    let expected = content(item).map_err(|_| BuildSession)?;
    Ok(official_signature(&expected, &item.signatures).is_some())
}

async fn reconcile_all(
    paths: &mut [NixPathInfoItem],
    authorized: &HashSet<String>,
    publisher: &Publisher,
    summary: &mut Summary,
    index: &LiveIndex,
    dir: &Path,
    failure: &mut Failure,
) -> Result<HashMap<String, Publication>, ProxyError> {
    failure.stage = "reuse";
    failure.selected = paths.len();
    failure.outside = paths
        .iter()
        .filter(|item| !authorized.contains(&item.path))
        .count();
    let mut report = Reconciliation {
        scope_ms: failure.scope_ms,
        closure_ms: failure.closure_ms,
        ..Default::default()
    };
    let mut states = reuse(paths, summary, index, &mut report).await?;
    // 图外仅允许复用可信内容。无本地官方签名时只按哈希批量读取已生效的官方证明，
    // 不把未授权路径或指纹送入预检，不对图外产物发起签名、上传或归档补传。
    failure.stage = "proofs";
    let mut candidates = HashMap::new();
    for (position, item) in paths.iter().enumerate() {
        if authorized.contains(&item.path) || states.contains_key(&item.path) {
            continue;
        }
        let hash = item.store_hash().ok_or(BuildSession)?;
        if index.current(&hash)?.is_none()
            && official_signature(&content(item).map_err(|_| BuildSession)?, &item.signatures)
                .is_none()
        {
            candidates.insert(hash, position);
        }
    }
    failure.proofs = publisher.supplement_official(paths, candidates).await;
    let paths = &*paths;
    failure.stage = "reconcile";
    let mut pending = Vec::new();
    let mut order = Order::new(paths);
    // 收尾补漏包括未命中、先前失败和证据失效。单独排队让其余路径继续合批核对。
    // 两组都要满足依赖就绪与授权条件，真正的导出仍受 Publisher 的传输槽限制。
    let fallback_hashes: HashSet<_> = report.fallback.iter().collect();
    let (mut proofs, mut fallback_queue) = (VecDeque::new(), VecDeque::new());
    let (mut checking, mut resolving) = (FuturesUnordered::new(), FuturesUnordered::new());
    let run = |id: usize| async move {
        (
            id,
            reconcile(&paths[id], publisher, authorized, index).await,
        )
    };
    loop {
        while let Some(id) = order.next() {
            if states.contains_key(&paths[id].path) {
                order.complete(id);
            } else if check_as_reuse(&paths[id], index, &fallback_hashes)? {
                proofs.push_back(id);
            } else {
                fallback_queue.push_back(id);
            }
        }
        while checking.len() < CAPTURE_WINDOW
            && let Some(id) = proofs.pop_front()
        {
            checking.push(run(id));
        }
        while resolving.len() < PUBLICATION_WINDOW
            && let Some(id) = fallback_queue.pop_front()
        {
            resolving.push(run(id));
        }
        let Some((id, result)) = stream::select(&mut checking, &mut resolving).next().await else {
            break;
        };
        // 异常路径不解锁其引用方，独立分支继续。环内成员提交完毕后才解锁环外路径。
        let Ok((state, entry)) = result else {
            failure.failed += 1;
            let item = &paths[id];
            if !authorized.contains(&item.path)
                && item
                    .store_hash()
                    .is_some_and(|hash| matches!(index.current(&hash), Ok(None)))
                && content(item)
                    .is_ok_and(|expected| official_signature(&expected, &item.signatures).is_none())
            {
                failure.unproven += 1;
            }
            continue;
        };
        order.complete(id);
        let path = &paths[id].path;
        if let Some(entry) = entry {
            summary.uploaded.insert(path.clone(), entry);
        }
        if matches!(state, Publication::Pending(_)) {
            pending.push(id);
        } else {
            states.insert(path.clone(), state);
        }
    }
    // 环内等待者、跨机或构建期间已登记的待发布项仍需复查。
    failure.stage = "pending";
    failure.pending = pending.len();
    let mut checks = stream::iter(pending)
        .map(run)
        .buffer_unordered(PUBLICATION_WINDOW);
    while let Some((id, result)) = checks.next().await {
        let (state, entry) = result?;
        let path = &paths[id].path;
        if let Some(entry) = entry {
            summary.uploaded.insert(path.clone(), entry);
        }
        states.insert(path.clone(), state);
    }
    if states.len() != paths.len() {
        failure.stage = "reconcile";
        failure.missing = paths.len().saturating_sub(states.len());
        return Err(BuildSession);
    }
    // 观测失败不影响回执。仅在受保护的会话目录记录去重范围，补漏是远端复核的子集。
    if let Ok(bytes) = to_vec(&report) {
        let _ = save(&dir.join("reconciliation.json"), &bytes);
    }
    Ok(states)
}

async fn publish(
    capture: &mut Capture,
    authorized: &HashSet<String>,
    publisher: &Publisher,
    mut summary: Summary,
    index: &LiveIndex,
    dir: &Path,
    failure: &mut Failure,
) -> Result<HashMap<StoreHash, PathOutcome>, ProxyError> {
    let mut states = reconcile_all(
        &mut capture.paths,
        authorized,
        publisher,
        &mut summary,
        index,
        dir,
        failure,
    )
    .await?;
    failure.stage = "publication";
    let mut uploaded = summary.uploaded;
    let mut baseline = HashMap::new();
    let mut outcomes = HashMap::new();
    for item in &mut capture.paths {
        let hash = item.store_hash().ok_or(BuildSession)?;
        let state = states.remove(&item.path).ok_or(BuildSession)?;
        let outcome = match state {
            Publication::Pending(_) => {
                failure.stage = "pending";
                return Err(BuildSession);
            }
            Publication::Official(official) => {
                item.signatures = vec![official.signature];
                PathOutcome::Official
            }
            Publication::Published(stored) => {
                let expected = content(item).map_err(|_| BuildSession)?;
                let covered = index.covered(&hash, &expected);
                baseline.insert(
                    hash.clone(),
                    Delivery {
                        archive: stored.entry.nar_digest.clone(),
                        stored: stored.entry.narinfo_meta.file_size,
                        verified: verify_private(item, &index.key).is_ok(),
                        covered,
                        served: index.delivered(&hash, &stored.entry),
                    },
                );
                capture.private.insert(hash.clone(), *stored);
                match uploaded.remove(&item.path) {
                    Some(entry) => PathOutcome::Uploaded(entry),
                    None => PathOutcome::Reused,
                }
            }
        };
        if outcomes.insert(hash, outcome).is_some() {
            return Err(BuildSession);
        }
    }
    failure.unmatched_uploads = uploaded.len();
    if !uploaded.is_empty() {
        return Err(BuildSession);
    }
    failure.stage = "restores";
    capture.restores = publisher
        .restored(&capture.private)
        .map_err(|_| BuildSession)?;
    if let Ok(bytes) = to_vec(&baseline) {
        let _ = write(dir.join("reused.json"), bytes);
    }
    Ok(outcomes)
}

pub(super) async fn finish(
    dir: &Path,
    graph: &Graph,
    index: &LiveIndex,
    publisher: &Publisher,
    summary: Summary,
) -> Result<u8, ProxyError> {
    let mut failure = Failure {
        stage: "scope",
        drain_ms: summary.finished_at_ms.saturating_sub(summary.started_at_ms),
        ..Default::default()
    };
    let result = complete(dir, graph, index, publisher, summary, &mut failure).await;
    if result.is_err()
        && let Ok(bytes) = to_vec(&failure)
    {
        let _ = save(&dir.join("capture-failure.json"), &bytes);
    }
    result
}

async fn complete(
    dir: &Path,
    graph: &Graph,
    index: &LiveIndex,
    publisher: &Publisher,
    mut summary: Summary,
    failure: &mut Failure,
) -> Result<u8, ProxyError> {
    let start = Instant::now();
    let scope = graph
        .scope(&read(dir.join("report.json")).map_err(|_| BuildSession)?)
        .await?;
    failure.scope_ms = start.elapsed().as_millis();
    failure.stage = "rejected";
    // 只有派生图选定的输入、已实现的输出和本轮代理自行生成的探针可以签名或上传。
    let mut authorized = scope.paths.iter().cloned().collect::<HashSet<_>>();
    if !summary.rejected_paths.is_empty() {
        // 永久拒绝向引用方传播。其余路径仍可补漏，无需探针，也不能签发完整回执。
        let paths = closure(scope.paths).await?;
        let mut parents = HashMap::<_, Vec<_>>::new();
        for item in &paths {
            for dependency in &item.references {
                parents.entry(dependency).or_default().push(&item.path);
            }
        }
        let mut blocked = HashSet::new();
        let mut queue = summary.rejected_paths.iter().collect::<Vec<_>>();
        while let Some(path) = queue.pop() {
            if blocked.insert(path)
                && let Some(users) = parents.get(path)
            {
                queue.extend(users);
            }
        }
        let mut paths = paths
            .iter()
            .filter(|item| !blocked.contains(&item.path))
            .cloned()
            .collect::<Vec<_>>();
        let _ = reconcile_all(
            &mut paths,
            &authorized,
            publisher,
            &mut summary,
            index,
            dir,
            failure,
        )
        .await;
        failure.stage = "rejected";
        return Err(BuildSession);
    }
    if scope.paths.is_empty() && scope.partial.is_some() {
        return Ok(2);
    }
    failure.stage = "probe";
    let run = Env::parse("GITHUB_RUN_ID").ok_or(BuildSession)?;
    let attempt = attempt().map_err(|_| BuildSession)?.ok_or(BuildSession)?;
    let system = SystemArch::from(Env::get("NIXCACHE_SYSTEM").ok_or(BuildSession)?.as_str());
    let probe = probe(system, run, attempt).await?;
    let mut inputs = scope.paths;
    if !authorized.insert(probe.clone()) {
        return Err(BuildSession);
    }
    inputs.push(probe.clone());
    failure.stage = "closure";
    let start = Instant::now();
    let paths = closure(inputs).await?;
    failure.closure_ms = start.elapsed().as_millis();
    failure.stage = "runtime";
    let items: HashMap<_, _> = paths.iter().map(|p| (&p.path, p)).collect();
    let mut runtime = HashSet::new();
    let mut pending = scope.roots.iter().collect::<Vec<_>>();
    while let Some(path) = pending.pop() {
        if runtime.insert(path.clone()) {
            pending.extend(&items.get(path).ok_or(BuildSession)?.references);
        }
    }
    let mut runtime = runtime.into_iter().collect::<Vec<_>>();
    runtime.sort_unstable();
    let active = ClosureEngine::extract_gc_roots(paths.iter().map(|p| &p.path));
    let mut capture = Capture {
        build_json_mode: Some(CaptureMode::BuildClosure),
        partial: scope.partial,
        input: Env::get("NIXCACHE_INPUT_ID"),
        attempt: Some(attempt),
        roots: scope.roots,
        paths,
        runtime,
        probe: Some(probe),
        ..Default::default()
    };
    capture.validate_probe().map_err(|_| BuildSession)?;
    let outcomes = publish(
        &mut capture,
        &authorized,
        publisher,
        summary,
        index,
        dir,
        failure,
    )
    .await?;
    failure.stage = "receipt";
    let receipt = BuildReceipt::new(
        system,
        Env::get("NIXCACHE_REPO").ok_or(BuildSession)?,
        seconds_z(UtcDateTime::now()),
        Some(index.key.clone()),
        outcomes,
        active,
        Some(publisher.origin().map_err(|_| BuildSession)?),
    )
    .map_err(|_| BuildSession)?;
    let submission = Submission { receipt, capture };
    failure.stage = "validate";
    submission.validate(&index.key).map_err(|_| BuildSession)?;
    failure.stage = "save";
    save(
        &dir.join("receipt.json"),
        &to_vec(&submission).map_err(|_| BuildSession)?,
    )?;
    Ok(1)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::{IndexEntry, LiveIndex, NixPathInfoItem, check_as_reuse};

    #[test]
    fn only_authenticated_official_candidates_share_the_reuse_window() {
        // 与真实 Nix 回环使用同一份官方签名及原始内容信息。
        let mut item = NixPathInfoItem {
            path: "/nix/store/5sc7wjjhx2y9gmmcagai9nkvardf0gg6-libSystem-B".into(),
            nar_hash: "sha256-ReMsYzigTkqkmwASOY/BUutxCKUHdjL5xe2LJqNJvOw=".into(),
            nar_size: 432,
            signatures: vec!["cache.nixos.org-1:fFGfj6eZeickwU5RdMOxeb3hdsb3LDmnVMIovajb5jsJZwZmoDX+8mOE4yLOa83XswxjFtIMoExI7xOo5NAVAg==".into()],
            ..Default::default()
        };
        let hash = item.store_hash().unwrap();
        let fallback = HashSet::from([&hash]);
        let missing = LiveIndex::fixture("", HashMap::new());
        let private =
            LiveIndex::fixture("", HashMap::from([(hash.clone(), IndexEntry::default())]));
        assert!(check_as_reuse(&item, &missing, &fallback).unwrap());
        assert!(!check_as_reuse(&item, &private, &fallback).unwrap());
        item.nar_size += 1;
        assert!(!check_as_reuse(&item, &missing, &fallback).unwrap());
        item.nar_size -= 1;
        item.signatures.clear();
        assert!(!check_as_reuse(&item, &missing, &fallback).unwrap());
    }
}
