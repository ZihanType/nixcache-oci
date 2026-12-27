//! 收尾只接受原登记图的构建结果。报告、磁盘明细和钩子都不能单独授予签名权限。
use std::{
    collections::{HashMap, HashSet},
    fs::{read, read_to_string, write},
    io::Write,
    mem,
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::{StreamExt, stream};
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
    BuildSession, CAPTURE, Graph, LiveIndex, ProxyError, Publisher, checked, stream::Summary,
};
use crate::{
    artifact::private_file,
    env::Env,
    nix::{CaptureMode, ClosureEngine, NixCli, ParallelExportConfig, filter::NixPathInfoItem},
    publish::Publication,
    receipt::{Capture, Submission, attempt, content, verify_private},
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

// 每个已选输出只读一次。已知本机存在的源码和产物之外，只能沿其 Nix 引用边继续。
async fn closure(mut pending: Vec<String>) -> Result<Vec<NixPathInfoItem>, ProxyError> {
    let mut paths = HashMap::new();
    while !pending.is_empty() {
        pending.sort_unstable();
        pending.dedup();
        let items = match NixCli.get_path_infos_typed(&pending).await {
            Ok(items) => items,
            Err(_) if pending.len() > 1 => {
                // 批量 path-info 也会尝试拓扑排序。逐项只取这条路径和它的直接引用。
                let mut items = Vec::new();
                for path in pending.chunks(1) {
                    items.extend(
                        NixCli
                            .get_path_infos_typed(path)
                            .await
                            .map_err(|_| BuildSession)?,
                    );
                }
                items
            }
            Err(_) => return Err(BuildSession),
        };
        if items.iter().map(|item| &item.path).ne(&pending) {
            return Err(BuildSession);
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

type Uploaded = HashMap<String, Box<IndexEntry>>;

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
) -> Result<(Publication, Option<Box<IndexEntry>>), ProxyError> {
    let (expected, prepared) = publisher
        .prepare_item(item.clone())
        .await
        .map_err(|_| BuildSession)?;
    let uploaded = prepared.uploaded();
    let state = publisher
        .submit(expected, prepared)
        .await
        .map_err(|_| BuildSession)?;
    Ok((state, uploaded))
}

async fn publish(
    capture: &mut Capture,
    publisher: &Publisher,
    mut uploaded: Uploaded,
    index: &LiveIndex,
    dir: &Path,
) -> Result<HashMap<StoreHash, PathOutcome>, ProxyError> {
    let mut states = HashMap::new();
    let mut failed = false;
    let mut baseline = HashMap::new();
    // 先补齐所有可授权路径，再复查等待同一闭包中其他路径的项。单项失败不打断其余产物。
    let mut pending = capture.paths.clone();
    for _ in 0..2 {
        let mut results = stream::iter(mem::take(&mut pending))
            .map(|item| async move {
                let result = reconcile(&item, publisher).await;
                (item, result)
            })
            .buffer_unordered(ParallelExportConfig::default_concurrency());
        while let Some((item, result)) = results.next().await {
            let Ok((state, entry)) = result else {
                failed = true;
                continue;
            };
            if let Some(entry) = entry {
                uploaded.insert(item.path.clone(), entry);
            }
            if matches!(state, Publication::Pending(_)) {
                pending.push(item);
            } else {
                states.insert(item.path.clone(), state);
            }
        }
    }
    if failed || !pending.is_empty() {
        return Err(BuildSession);
    }
    let mut outcomes = HashMap::new();
    for item in &mut capture.paths {
        let hash = item.store_hash().ok_or(BuildSession)?;
        let state = states.remove(&item.path).ok_or(BuildSession)?;
        let outcome = match state {
            Publication::Pending(_) => return Err(BuildSession),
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
    if !uploaded.is_empty() {
        return Err(BuildSession);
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
    publisher: &Publisher,
    summary: Summary,
) -> Result<u8, ProxyError> {
    let scope = graph
        .scope(&read(dir.join("report.json")).map_err(|_| BuildSession)?)
        .await?;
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
        stream::iter(paths.iter().filter(|item| !blocked.contains(&item.path)))
            .for_each_concurrent(
                ParallelExportConfig::default_concurrency(),
                |item| async move {
                    let _ = reconcile(item, publisher).await;
                },
            )
            .await;
        return Err(BuildSession);
    }
    if scope.paths.is_empty() && scope.partial.is_some() {
        return Ok(2);
    }
    let run = Env::parse("GITHUB_RUN_ID").ok_or(BuildSession)?;
    let attempt = attempt().map_err(|_| BuildSession)?.ok_or(BuildSession)?;
    let system = SystemArch::from(Env::get("NIXCACHE_SYSTEM").ok_or(BuildSession)?.as_str());
    let probe = probe(system, run, attempt).await?;
    let mut inputs = scope.paths;
    if inputs.contains(&probe) {
        return Err(BuildSession);
    }
    inputs.push(probe.clone());
    let paths = closure(inputs).await?;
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
    let outcomes = publish(&mut capture, publisher, summary.uploaded, index, dir).await?;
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
    submission.validate(&index.key).map_err(|_| BuildSession)?;
    save(
        &dir.join("receipt.json"),
        &to_vec(&submission).map_err(|_| BuildSession)?,
    )?;
    Ok(1)
}
