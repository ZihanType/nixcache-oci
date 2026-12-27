//! Nix 同步钩子只尝试发送本地数据报。接收方单独核实本轮授权与 Store 记录。
use std::{
    collections::HashSet,
    env,
    fs::{DirBuilder, File, rename, write},
    io::{ErrorKind, Write},
    iter::once,
    os::unix::{
        fs::{DirBuilderExt, symlink},
        net::UnixDatagram as Sender,
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use serde_json::to_vec;
use tempfile::tempdir;
use tokio::{
    net::UnixDatagram,
    spawn,
    sync::{
        mpsc::{Receiver, Sender as Queue, channel},
        oneshot,
    },
    task::JoinHandle,
    try_join,
};

use super::ProxyError::{self, BuildSession};
use crate::{
    nix::{NixCli, STORE_PATH_BATCH_SIZE, filter::NixPathInfoItem},
    receipt::content,
};

mod graph;

use graph::Graph;

const HOOK: &str = "post-build-hook";
const NOTIFY: &str = "notify";

// 在创建 Tokio 运行时、解析命令参数和读取任何凭据之前处理 daemon 的钩子调用。
// 一个数据报对应一对路径，避免多输出通知超过系统限制。忙碌或失联时由收尾核对补漏。
pub fn notify_nix_build() -> bool {
    let Some(path) = env::args_os().next().map(PathBuf::from) else {
        return false;
    };
    if path.file_name().is_none_or(|name| name != HOOK) {
        return false;
    }
    if let (Ok(drv), Ok(outputs), Ok(socket)) = (
        env::var("DRV_PATH"),
        env::var("OUT_PATHS"),
        Sender::unbound(),
    ) && socket.set_nonblocking(true).is_ok()
    {
        for output in outputs.split_whitespace() {
            let _ = socket.send_to(
                format!("{drv} {output}").as_bytes(),
                path.with_file_name(NOTIFY),
            );
        }
    }
    true
}

pub(super) struct Session {
    stop: oneshot::Sender<()>,
    work: JoinHandle<Result<(), ProxyError>>,
}

impl Session {
    pub(super) async fn finish(self) -> Result<(), ProxyError> {
        let _ = self.stop.send(());
        self.work.await.map_err(|_| BuildSession)?
    }
}

pub(super) async fn start(targets: &Path, dir: &Path, repo: &str) -> Result<Session, ProxyError> {
    let graph = Graph::load(targets, repo).await?;
    DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|_| BuildSession)?;
    // 每次启动使用独立的随机入口，旧钩子不能把上轮通知交给新代理。
    let endpoint = tempdir().map_err(|_| BuildSession)?;
    let hook = endpoint.path().join(HOOK);
    let socket = UnixDatagram::bind(endpoint.path().join(NOTIFY)).map_err(|_| BuildSession)?;
    symlink(env::current_exe().map_err(|_| BuildSession)?, &hook).map_err(|_| BuildSession)?;
    let report = File::create_new(dir.join("authorized.jsonl")).map_err(|_| BuildSession)?;
    write(dir.join(".hook"), hook.as_os_str().as_encoded_bytes()).map_err(|_| BuildSession)?;
    rename(dir.join(".hook"), dir.join("hook")).map_err(|_| BuildSession)?;
    let (stop, finished) = oneshot::channel();
    // 每个阶段只缓冲一次批量 Store 查询的路径数。钩子在系统数据报缓冲区满时直接返回。
    let (notify, notices) = channel(STORE_PATH_BATCH_SIZE);
    let (verified, events) = channel(STORE_PATH_BATCH_SIZE);
    let work = spawn(async move {
        let _endpoint = endpoint;
        try_join!(
            receive(socket, finished, notify),
            authorize(graph, notices, verified),
            consume(events, report),
        )?;
        Ok(())
    });
    Ok(Session { stop, work })
}

struct Notification {
    drv: String,
    output: String,
    observed_at_ms: u128,
}

// 只在代理内构造，禁止从磁盘明细或网络反序列化取得发布权限。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizedOutput {
    observed_at_ms: u128,
    #[serde(flatten)]
    item: NixPathInfoItem,
}

async fn receive(
    socket: UnixDatagram,
    mut finished: oneshot::Receiver<()>,
    queue: Queue<Notification>,
) -> Result<(), ProxyError> {
    // 两个 Nix Store 路径（各自名称上限 211 字节）及分隔符，另留余量以识别截断。
    let mut data = [0u8; 1024];
    let mut draining = false;
    loop {
        let received = if draining {
            match socket.try_recv(&mut data) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                result => result,
            }
        } else {
            tokio::select! {
                result = socket.recv(&mut data) => result,
                _ = &mut finished => {
                    draining = true;
                    continue;
                }
            }
        };
        let n = received.map_err(|_| BuildSession)?;
        if n < data.len()
            && let Some((drv, output)) = str::from_utf8(&data[..n])
                .ok()
                .and_then(|v| v.split_once(' '))
        {
            let notification = Notification {
                drv: drv.into(),
                output: output.into(),
                observed_at_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| BuildSession)?
                    .as_millis(),
            };
            queue.send(notification).await.map_err(|_| BuildSession)?;
        }
    }
}

async fn authorize(
    graph: Graph,
    mut notices: Receiver<Notification>,
    verified: Queue<AuthorizedOutput>,
) -> Result<(), ProxyError> {
    let mut seen = HashSet::new();
    while let Some(Notification {
        drv,
        output,
        observed_at_ms,
    }) = notices.recv().await
    {
        let Some(sources) = graph.sources_for(&drv, &output) else {
            continue;
        };
        if seen.contains(&output) {
            continue;
        }
        let paths: Vec<_> = once(output.clone())
            .chain(sources.iter().filter(|src| !seen.contains(*src)).cloned())
            .collect();
        let Ok(items) = NixCli.get_path_infos_typed(&paths).await else {
            continue;
        };
        if !items.iter().any(|item| {
            item.path == output && item.deriver.as_ref() == Some(&drv) && content(item).is_ok()
        }) {
            continue;
        }
        for item in items {
            if (item.path == output || sources.contains(&item.path))
                && content(&item).is_ok()
                && seen.insert(item.path.clone())
            {
                verified
                    .send(AuthorizedOutput {
                        observed_at_ms,
                        item,
                    })
                    .await
                    .map_err(|_| BuildSession)?;
            }
        }
    }
    Ok(())
}

// 发布方直接消费已核实的内存事件。明细仅供本次会话核对，不能拿来授权另一轮。
async fn consume(
    mut events: Receiver<AuthorizedOutput>,
    mut report: File,
) -> Result<(), ProxyError> {
    while let Some(event) = events.recv().await {
        let mut line = to_vec(&event).map_err(|_| BuildSession)?;
        line.push(b'\n');
        report.write_all(&line).map_err(|_| BuildSession)?;
    }
    Ok(())
}
