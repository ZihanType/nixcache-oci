//! Nix 同步钩子只尝试发送本地数据报。接收方单独核实本轮授权与 Store 记录。
use std::{
    collections::HashSet,
    env,
    fs::{DirBuilder, File, read_to_string, rename, write},
    io::{ErrorKind, Read, copy, stdin},
    iter::once,
    os::unix::{
        fs::{DirBuilderExt, symlink},
        net::UnixDatagram as Sender,
    },
    path::{Path, PathBuf},
    pin::pin,
    process::Output,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::{Stream, StreamExt, stream::iter};
use serde::Serialize;
use serde_json::to_vec;
use tempfile::{NamedTempFile, tempdir};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixDatagram, UnixListener, UnixStream},
    process::Command,
    spawn,
    sync::{
        mpsc::{Receiver, Sender as Queue, channel},
        oneshot,
    },
    task::JoinHandle,
    time::timeout,
    try_join,
};

use super::{
    AppState, LiveIndex,
    ProxyError::{self, BuildSession},
};
use crate::{
    artifact::write_new,
    metadata::ReadClient,
    nix::{NixCli, STORE_PATH_BATCH_SIZE, filter::NixPathInfoItem},
    options::SigningKeyArgs,
    publish::Publisher,
    receipt::{content, official_signature},
};

mod capture;
mod graph;
mod order;
mod stream;

async fn checked(cmd: &mut Command) -> Result<Output, ProxyError> {
    let result = cmd.output().await.map_err(|_| BuildSession)?;
    result
        .status
        .success()
        .then_some(result)
        .ok_or(BuildSession)
}

pub use capture::capture;
use graph::Graph;

const HOOK: &str = "post-build-hook";
const NOTIFY: &str = "notify";
const DRAIN: &str = "drain";
const CAPTURE: &str = "capture";

fn now() -> Result<u128, ProxyError> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| BuildSession)?
        .as_millis())
}

/// 私有会话套接字只接受排空请求，不提供路径输入或签名接口。十分钟后拒绝无限期等待。
pub async fn drain(dir: &Path) -> Result<(), ProxyError> {
    let hook = PathBuf::from(read_to_string(dir.join("hook")).map_err(|_| BuildSession)?);
    let mut socket = UnixStream::connect(hook.with_file_name(DRAIN))
        .await
        .map_err(|_| BuildSession)?;
    match timeout(Duration::from_mins(10), socket.read_u8()).await {
        Ok(Ok(1)) => Ok(()),
        _ => Err(BuildSession),
    }
}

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

pub(super) struct Prepared {
    graph: Graph,
    traversal_ms: u128,
    index_ms: u128,
}

// 派生登记和远端索引加载相互独立。两者都通过后才允许代理交付钩子。
pub(super) async fn prepare(
    targets: &Path,
    reader: ReadClient,
    key: String,
) -> Result<(LiveIndex, Prepared), ProxyError> {
    let ReadClient::Actions(client) = &reader else {
        return Err(BuildSession);
    };
    let identity = client.identity().clone();
    let ((graph, traversal_ms), (index, index_ms)) = try_join!(
        async {
            let start = Instant::now();
            let graph = Graph::load(targets, &identity).await?;
            Ok::<_, ProxyError>((graph, start.elapsed().as_millis()))
        },
        async {
            let start = Instant::now();
            let index = LiveIndex::open(reader, key).await?;
            Ok((index, start.elapsed().as_millis()))
        }
    )?;
    Ok((
        index,
        Prepared {
            graph,
            traversal_ms,
            index_ms,
        },
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Preparation<'a> {
    before: &'a HashSet<String>,
    traversal_ms: u128,
    index_ms: u128,
    index_entries: usize,
}

pub(super) async fn start(
    plan: Prepared,
    dir: &Path,
    state: &AppState,
    signing_key_stdin: bool,
) -> Result<Session, ProxyError> {
    let Some(ReadClient::Actions(client)) = &state.index.live.client else {
        return Err(BuildSession);
    };
    let Prepared {
        graph,
        traversal_ms,
        index_ms,
    } = plan;
    // nix store sign 需要文件名。只在本机保留权限为 0600 的临时文件，排空时一并释放。
    let secret = if signing_key_stdin {
        let mut key = NamedTempFile::new().map_err(|_| BuildSession)?;
        // Nix Ed25519 密钥为带名称的单行文本，只需预留一个 4 KiB 页面。
        let size = copy(&mut stdin().take(4097), &mut key).map_err(|_| BuildSession)?;
        if !(1..=4096).contains(&size) {
            return Err(BuildSession);
        }
        Some(key)
    } else {
        None
    };
    let signing = SigningKeyArgs {
        signing_key_file: secret.as_ref().map(|key| key.path().into()),
    };
    let mut publisher =
        Publisher::with_clients(client.clone().batched(), state.oci_client.clone(), &signing)
            .await
            .map_err(|_| BuildSession)?;
    DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|_| BuildSession)?;
    // 观测只接收本机的构建前快照。授权仍来自内存中的登记图，绝不读回观测数据。
    let preparation = Preparation {
        before: graph.existing(),
        traversal_ms,
        index_ms,
        index_entries: state.index.live.baseline.len(),
    };
    if let Ok(bytes) = to_vec(&preparation) {
        let _ = write_new(&dir.join("preparation.json"), &bytes);
    }
    // 每次启动使用独立的随机入口，旧钩子不能把上轮通知交给新代理。
    let endpoint = tempdir().map_err(|_| BuildSession)?;
    let hook = endpoint.path().join(HOOK);
    let control = UnixListener::bind(endpoint.path().join(DRAIN)).map_err(|_| BuildSession)?;
    let finalize = UnixListener::bind(endpoint.path().join(CAPTURE)).map_err(|_| BuildSession)?;
    let socket = UnixDatagram::bind(endpoint.path().join(NOTIFY)).map_err(|_| BuildSession)?;
    symlink(env::current_exe().map_err(|_| BuildSession)?, &hook).map_err(|_| BuildSession)?;
    let report = File::create_new(dir.join("authorized.jsonl")).map_err(|_| BuildSession)?;
    let records = File::create_new(dir.join("stream.jsonl")).map_err(|_| BuildSession)?;
    let dir = dir.to_owned();
    write(dir.join(".hook"), hook.as_os_str().as_encoded_bytes()).map_err(|_| BuildSession)?;
    rename(dir.join(".hook"), dir.join("hook")).map_err(|_| BuildSession)?;
    let (stop, finished) = oneshot::channel();
    // 每个阶段只缓冲一次批量 Store 查询的路径数。钩子在系统数据报缓冲区满时直接返回。
    let (notify, notices) = channel(STORE_PATH_BATCH_SIZE);
    let (verified, events) = channel(STORE_PATH_BATCH_SIZE);
    let index = state.index.live.clone();
    let work = spawn(async move {
        let _endpoint = endpoint;
        let ((reply, started_at_ms, reconcile), _, mut summary) = try_join!(
            receive(socket, control, finalize, finished, notify),
            authorize(&graph, &index, notices, verified),
            stream::consume(events, report, records, &publisher),
        )?;
        summary.started_at_ms = started_at_ms;
        summary.finished_at_ms = now()?;
        write(
            dir.join(".drained"),
            to_vec(&summary).map_err(|_| BuildSession)?,
        )
        .map_err(|_| BuildSession)?;
        rename(dir.join(".drained"), dir.join("drained.json")).map_err(|_| BuildSession)?;
        let mut status = u8::from(summary.rejected == 0);
        if reconcile {
            publisher.begin_capture();
            let result = capture::finish(&dir, &graph, &index, &publisher, summary).await;
            status = result.unwrap_or_default();
        }
        // 失败时没有完整回执，仍保存补传经过。诊断写入不改变构建结果。
        if publisher.save_restores(&dir).is_err() {
            eprintln!("警告：无法保存补传诊断");
        }
        drop(secret);
        if let Some(mut reply) = reply {
            reply.write_u8(status).await.map_err(|_| BuildSession)?;
        }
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
    built: bool,
    observed_at_ms: u128,
    covered: bool,
    #[serde(skip)]
    official: bool,
    #[serde(skip)]
    in_graph: bool,
    #[serde(flatten)]
    item: NixPathInfoItem,
}

async fn receive(
    socket: UnixDatagram,
    control: UnixListener,
    finalize: UnixListener,
    mut finished: oneshot::Receiver<()>,
    queue: Queue<Notification>,
) -> Result<(Option<UnixStream>, u128, bool), ProxyError> {
    // 两个 Nix Store 路径（各自名称上限 211 字节）及分隔符，另留余量以识别截断。
    let mut data = [0u8; 1024];
    let mut drained = None;
    loop {
        let received = if drained.is_some() {
            match socket.try_recv(&mut data) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => return drained.ok_or(BuildSession),
                result => result,
            }
        } else {
            tokio::select! {
                result = socket.recv(&mut data) => result,
                _ = &mut finished => {
                    drained = Some((None, now()?, false));
                    continue;
                }
                client = finalize.accept() => {
                    drained = Some((Some(client.map_err(|_| BuildSession)?.0), now()?, true));
                    continue;
                }
                client = control.accept() => {
                    drained = Some((Some(client.map_err(|_| BuildSession)?.0), now()?, false));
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
                observed_at_ms: now()?,
            };
            queue.send(notification).await.map_err(|_| BuildSession)?;
        }
    }
}

// 每批本机查询仅产生候选。实际送入队列时仍须与构建通知去重。
async fn preload(batch: &[String], index: &LiveIndex) -> Vec<AuthorizedOutput> {
    let Ok(items) = NixCli.local_path_infos(batch).await else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for item in items {
        if !batch.contains(&item.path) {
            continue;
        }
        let Ok(expected) = content(&item) else {
            continue;
        };
        let covered = item
            .store_hash()
            .is_some_and(|hash| index.covered(&hash, &expected));
        let official = official_signature(&expected, &item.signatures).is_some();
        if !covered && (!official || item.references.iter().any(|path| path != &item.path)) {
            continue;
        }
        let Ok(observed_at_ms) = now() else { continue };
        candidates.push(AuthorizedOutput {
            built: false,
            in_graph: true,
            observed_at_ms,
            covered,
            official,
            item,
        });
    }
    candidates
}

// 通知和排空优先。空闲预登记先等候发送名额，再取下一条候选。
// 即使等候期间收到通知，尚未发送的候选也仍留在原批次中。
async fn next_notice(
    notices: &mut Receiver<Notification>,
    verified: &Queue<AuthorizedOutput>,
    seen: &mut HashSet<String>,
    idle: &mut (impl Stream<Item = AuthorizedOutput> + Unpin),
) -> Result<Option<Notification>, ProxyError> {
    loop {
        let ready = async {
            let slot = verified.reserve().await.map_err(|_| BuildSession)?;
            Ok::<_, ProxyError>(idle.next().await.map(|event| (slot, event)))
        };
        let next = tokio::select! {
            biased;
            notice = notices.recv() => return Ok(notice),
            next = ready => next?,
        };
        let Some((slot, event)) = next else {
            return Ok(notices.recv().await);
        };
        if seen.insert(event.item.path.clone()) {
            slot.send(event);
        }
    }
}

async fn authorize(
    graph: &Graph,
    index: &LiveIndex,
    mut notices: Receiver<Notification>,
    verified: Queue<AuthorizedOutput>,
) -> Result<(), ProxyError> {
    let mut seen = HashSet::new();
    let existing = graph.present();
    let idle = iter(existing.chunks(STORE_PATH_BATCH_SIZE))
        .then(|batch| preload(batch, index))
        .flat_map(iter);
    let mut idle = pin!(idle);
    while let Some(Notification {
        drv,
        output,
        observed_at_ms,
    }) = next_notice(&mut notices, &verified, &mut seen, &mut idle).await?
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
        // 从已核准产物沿真实运行引用扩展。初始输出先入队，不等待依赖核实。
        let mut batch = items;
        let mut requested = paths.into_iter().collect::<HashSet<_>>();
        loop {
            let mut next = HashSet::new();
            for item in batch {
                if requested.contains(&item.path)
                    && let Ok(expected) = content(&item)
                    && !seen.contains(&item.path)
                {
                    // 运行闭包可能含未在派生输入中直接列出的依赖。图外路径只有本地官方
                    // 证据通过验签才能登记，不能查询第三方、签名或上传，也不能沿未知路径继续。
                    let official = official_signature(&expected, &item.signatures).is_some();
                    let in_graph = graph.authorizes(&item.path);
                    if !in_graph && !official {
                        continue;
                    }
                    seen.insert(item.path.clone());
                    next.extend(
                        item.references
                            .iter()
                            .filter(|path| !seen.contains(*path))
                            .cloned(),
                    );
                    let covered = item
                        .store_hash()
                        .is_some_and(|hash| index.covered(&hash, &expected));
                    verified
                        .send(AuthorizedOutput {
                            built: item.path == output,
                            in_graph,
                            observed_at_ms,
                            covered,
                            official,
                            item,
                        })
                        .await
                        .map_err(|_| BuildSession)?;
                }
            }
            next.retain(|path| !seen.contains(path));
            if next.is_empty() {
                break;
            }
            let paths = next.iter().cloned().collect::<Vec<_>>();
            let Ok(items) = NixCli.local_path_infos(&paths).await else {
                break;
            };
            requested = next;
            batch = items;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, task::Poll};

    use futures_util::{poll, stream::iter};
    use tokio::{pin, sync::mpsc::channel};

    use super::{AuthorizedOutput, NixPathInfoItem, Notification, next_notice};

    fn existing(path: &str) -> AuthorizedOutput {
        AuthorizedOutput {
            built: false,
            observed_at_ms: 0,
            covered: true,
            official: false,
            in_graph: true,
            item: NixPathInfoItem {
                path: path.to_owned(),
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn resume_idle_reuse_after_a_full_queue_without_delaying_notifications() {
        let (notify, mut notices) = channel(1);
        let (verified, mut uploads) = channel(1);
        verified.send(existing("busy")).await.unwrap();
        let mut seen = HashSet::new();
        let mut idle = iter([existing("first"), existing("first"), existing("second")]);
        {
            let waiting = next_notice(&mut notices, &verified, &mut seen, &mut idle);
            pin!(waiting);
            assert!(matches!(poll!(&mut waiting), Poll::Pending));
            notify
                .send(Notification {
                    output: "new".into(),
                    drv: "drv".into(),
                    observed_at_ms: 1,
                })
                .await
                .unwrap();
            assert_eq!(waiting.await.unwrap().unwrap().output, "new");
        }
        assert_eq!(uploads.recv().await.unwrap().item.path, "busy");
        let waiting = next_notice(&mut notices, &verified, &mut seen, &mut idle);
        pin!(waiting);
        for path in ["first", "second"] {
            assert!(matches!(poll!(&mut waiting), Poll::Pending));
            assert_eq!(
                uploads
                    .try_recv()
                    .expect("队列恢复后应继续预登记")
                    .item
                    .path,
                path
            );
        }
        drop(notify);
        assert!(waiting.await.unwrap().is_none());
        assert!(uploads.try_recv().is_err());
    }

    #[tokio::test]
    async fn drain_stops_queuing_unused_proofs() {
        let (notify, mut notices) = channel(1);
        let (verified, mut uploads) = channel(1);
        drop(notify);
        let mut seen = HashSet::new();
        let mut idle = iter([existing("deferred")]);
        assert!(
            next_notice(&mut notices, &verified, &mut seen, &mut idle)
                .await
                .unwrap()
                .is_none()
        );
        assert!(uploads.try_recv().is_err());
        assert!(seen.is_empty());
    }
}
