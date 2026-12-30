//! Nix 同步钩子只尝试发送本地数据报。接收方单独核实本轮授权与 Store 记录。
use error2::prelude::*;
use nixcache_core::PublicKey;
use nixcache_core::{Repository, StorePath};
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
use nixcache_core::{
    SystemArch,
    metadata::{BuildIdentity, BuildIdentityFields},
};
use nixcache_ghcr::{INDEX_TAG, OciClient, ReqwestTransport};
use serde::Serialize;
use serde_json::to_vec;
use tempfile::{NamedTempFile, tempdir};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    join,
    net::{UnixDatagram, UnixListener, UnixStream},
    process::Command,
    spawn,
    sync::{
        mpsc::{Receiver, Sender as Queue, channel},
        oneshot,
    },
    task::JoinHandle,
    time::{sleep, timeout},
    try_join,
};

use super::{
    AppState, LiveIndex, ProxyError,
    error::{BuildError, Failures},
};
use crate::{
    artifact::write_new,
    inputs::{Inputs, in_actions},
    nix::{NixCli, STORE_PATH_BATCH_SIZE, filter::NixPathInfoItem},
    options::SigningKeyArgs,
    receipt::{content, official_signature},
};

mod capture;
mod graph;
mod order;
mod stream;
mod upload;
use upload::Uploader;

async fn checked(cmd: &mut Command) -> Result<Output, ProxyError> {
    let result = cmd.output().await?;
    if result.status.success() {
        Ok(result)
    } else {
        Err(BuildError::Command {
            command: cmd.as_std().get_program().to_string_lossy().into_owned(),
            status: result.status,
        }
        .into())
    }
}

pub use capture::capture;
use graph::Graph;

const HOOK: &str = "post-build-hook";
const NOTIFY: &str = "notify";
const DRAIN: &str = "drain";
const CAPTURE: &str = "capture";

fn now() -> Result<u128, ProxyError> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())
}

/// 私有会话套接字只接受排空请求，不提供路径输入或签名接口。十分钟后拒绝无限期等待。
pub async fn drain(dir: &Path) -> Result<(), ProxyError> {
    let hook = PathBuf::from(read_to_string(dir.join("hook"))?);
    let mut socket = UnixStream::connect(hook.with_file_name(DRAIN)).await?;
    match timeout(Duration::from_mins(10), socket.read_u8()).await?? {
        1 => Ok(()),
        status => Err(BuildError::Status(status).into()),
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
        self.work.await?
    }
}

pub(super) struct Prepared {
    identity: BuildIdentity,
    input: String,
    system: SystemArch,
    graph: Graph,
    traversal_ms: u128,
    index_ms: u128,
}

// 派生登记和远端索引加载相互独立。两者都通过后才允许代理交付钩子。
pub(super) async fn prepare(
    targets: &Path,
    repo: &Repository,
    oci: OciClient<ReqwestTransport>,
    key: PublicKey,
    ctx: &Inputs,
    system: Option<SystemArch>,
    checksum: Option<&Path>,
) -> Result<(LiveIndex, Prepared), ProxyError> {
    let input = ctx.input()?.ok_or(BuildError::MissingInput)?;
    let system = system.ok_or(BuildError::MissingPlatform)?;
    if !in_actions() {
        return Err(BuildError::OutsideActions.into());
    }
    let identity = BuildIdentity::try_from(BuildIdentityFields {
        repo: repo.clone(),
        input_hash: BuildIdentity::input_hash(input.as_bytes()),
        run_id: ctx.run_id.ok_or(BuildError::MissingIdentity)?,
        run_attempt: ctx.run_attempt.ok_or(BuildError::MissingIdentity)?,
        source_ref: ctx.source_ref()?,
    })
    .attach()?;
    let (graph, index) = join!(
        async {
            // preload 与平台求值并行，公共工作流最后原子交付目标文件。等待上限与代理启动一致。
            if checksum.is_some() {
                timeout(Duration::from_mins(5), async {
                    while !targets.try_exists()? {
                        // 轮询只等待本机文件，最多额外等待十分之一秒。
                        sleep(Duration::from_millis(100)).await;
                    }
                    Ok::<_, ProxyError>(())
                })
                .await??;
            }
            let start = Instant::now();
            let graph = Graph::load(targets, &identity, system, &input, checksum).await?;
            Ok::<_, ProxyError>((graph, start.elapsed().as_millis()))
        },
        async {
            let start = Instant::now();
            let index = LiveIndex::open(oci.clone(), key.clone(), None).await?;
            Ok::<_, ProxyError>((index, start.elapsed().as_millis()))
        }
    );
    let ((graph, traversal_ms), (index, index_ms)) = match (graph, index) {
        (Ok(graph), Ok(index)) => (graph, index),
        (Err(error), Ok(_)) | (Ok(_), Err(error)) => return Err(error),
        (Err(graph), Err(index)) => return Err(Failures::pair(graph, index)),
    };
    // 交付钩子前核实可变标签。相同摘要沿用整份已验签视图，变化时重载并重设基线。
    let start = Instant::now();
    let index = if current(&oci, &index).await? {
        index
    } else {
        let next = LiveIndex::open(oci.clone(), key, None).await?;
        if !current(&oci, &next).await? {
            return Err(BuildError::ChangedIndex.into());
        }
        next
    };
    let index_ms = index_ms
        .checked_add(start.elapsed().as_millis())
        .ok_or(BuildError::CountOverflow)?;
    Ok((
        index,
        Prepared {
            identity,
            input,
            system,
            graph,
            traversal_ms,
            index_ms,
        },
    ))
}

async fn current(oci: &OciClient<ReqwestTransport>, index: &LiveIndex) -> Result<bool, ProxyError> {
    let raw = oci
        .manifests()
        .get_with_digest(&INDEX_TAG)
        .await
        .attach()?
        .ok_or(BuildError::MissingIndex)?;
    Ok(raw.digest() == &index.digest())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Preparation<'a> {
    before: &'a HashSet<StorePath>,
    traversal_ms: u128,
    index_ms: u128,
    index_entries: usize,
}

pub(super) async fn start(
    plan: Prepared,
    dir: &Path,
    state: &AppState,
    signing_key_stdin: bool,
    signing_key_file: Option<PathBuf>,
    ctx: &Inputs,
) -> Result<Session, ProxyError> {
    let Prepared {
        identity,
        input,
        system,
        graph,
        traversal_ms,
        index_ms,
    } = plan;
    // 只有受信代理能打开签名材料，加载到内存后立即释放 0600 临时文件。
    let secret = if signing_key_stdin {
        let mut key = NamedTempFile::new()?;
        // Nix Ed25519 密钥为带名称的单行文本，只需预留一个 4 KiB 页面。
        let size = copy(&mut stdin().take(4097), &mut key)?;
        if !(1..=4096).contains(&size) {
            return Err(BuildError::SigningKey.into());
        }
        Some(key)
    } else {
        None
    };
    let signing = SigningKeyArgs {
        signing_key_file: secret
            .as_ref()
            .map(|key| key.path().into())
            .or(signing_key_file),
    };
    let uploader = Uploader::new(identity, state, &signing, ctx, system, input).await?;
    drop(secret);
    DirBuilder::new().mode(0o700).create(dir)?;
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
    let endpoint = tempdir()?;
    let hook = endpoint.path().join(HOOK);
    let control = UnixListener::bind(endpoint.path().join(DRAIN))?;
    let finalize = UnixListener::bind(endpoint.path().join(CAPTURE))?;
    let socket = UnixDatagram::bind(endpoint.path().join(NOTIFY))?;
    symlink(env::current_exe()?, &hook)?;
    let report = File::create_new(dir.join("authorized.jsonl"))?;
    let records = File::create_new(dir.join("stream.jsonl"))?;
    let dir = dir.to_owned();
    write(dir.join(".hook"), hook.as_os_str().as_encoded_bytes())?;
    rename(dir.join(".hook"), dir.join("hook"))?;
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
            stream::consume(events, report, records, &uploader),
        )?;
        summary.started_at_ms = started_at_ms;
        summary.finished_at_ms = now()?;
        write(dir.join(".drained"), to_vec(&summary)?)?;
        rename(dir.join(".drained"), dir.join("drained.json"))?;
        let result = if reconcile {
            capture::finish(&dir, &graph, &index, &uploader, summary).await
        } else {
            Ok(u8::from(summary.rejected == 0))
        };
        // 回复码 0 表示本次请求失败，保存诊断或发送回复失败才是代理会话错误。
        let sent = if let Some(mut reply) = reply {
            reply
                .write_u8(result.as_ref().copied().unwrap_or(0))
                .await
                .map_err(ProxyError::Io)
        } else {
            Ok(())
        };
        Failures::check(
            [result.map(drop), sent]
                .into_iter()
                .filter_map(Result::err)
                .collect(),
        )
    });
    Ok(Session { stop, work })
}

struct Notification {
    drv: StorePath,
    output: StorePath,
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
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    return drained.ok_or_else(|| BuildError::NotDrained.into());
                }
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
                    drained = Some((Some(client?.0), now()?, true));
                    continue;
                }
                client = control.accept() => {
                    drained = Some((Some(client?.0), now()?, false));
                    continue;
                }
            }
        };
        let n = received?;
        if n < data.len()
            && let Some((drv, output)) = str::from_utf8(&data[..n])
                .ok()
                .and_then(|v| v.split_once(' '))
            && let Ok(drv) = StorePath::parse(drv).attach()
            && drv.ends_with(".drv")
            && let Ok(output) = StorePath::parse(output).attach()
        {
            let notification = Notification {
                drv,
                output,
                observed_at_ms: now()?,
            };
            queue
                .send(notification)
                .await
                .map_err(|_| BuildError::NotificationClosed)?;
        }
    }
}

// 每批本机查询仅产生候选。实际送入队列时仍须与构建通知去重。
async fn preload(batch: &[StorePath], index: &LiveIndex) -> Vec<AuthorizedOutput> {
    let Ok(items) = NixCli.local_path_infos(batch).await else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for item in items {
        if !batch.iter().any(|path| &item.path == path) {
            continue;
        }
        let Ok(expected) = content(&item) else {
            continue;
        };
        let covered = index.covered(item.store_hash(), &expected);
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
    seen: &mut HashSet<StorePath>,
    idle: &mut (impl Stream<Item = AuthorizedOutput> + Unpin),
) -> Result<Option<Notification>, ProxyError> {
    loop {
        let ready = async {
            let slot = verified
                .reserve()
                .await
                .map_err(|_| BuildError::AuthorizationClosed)?;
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
                    let covered = index.covered(item.store_hash(), &expected);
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
                        .map_err(|_| BuildError::AuthorizationClosed)?;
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

    use crate::nix::filter::NixPathInfoFields;
    use nixcache_core::StorePath;
    fn store_path(name: &str) -> StorePath {
        format!("/nix/store/00000000000000000000000000000000-{name}")
            .parse()
            .unwrap()
    }

    fn existing(path: &str) -> AuthorizedOutput {
        AuthorizedOutput {
            built: false,
            observed_at_ms: 0,
            covered: true,
            official: false,
            in_graph: true,
            item: NixPathInfoItem::try_from(NixPathInfoFields {
                path: store_path(path),
                nar_hash: format!("sha256:{}", "0".repeat(52)).parse().unwrap(),
                nar_size: 1.try_into().unwrap(),
                ca: None,
                deriver: None,
                registration_time: None,
                signatures: Vec::new(),
                references: Vec::new(),
            })
            .unwrap(),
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
                    output: store_path("new"),
                    drv: store_path("example.drv"),
                    observed_at_ms: 1,
                })
                .await
                .unwrap();
            assert_eq!(waiting.await.unwrap().unwrap().output, store_path("new"));
        }
        assert_eq!(uploads.recv().await.unwrap().item.path, store_path("busy"));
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
                store_path(path)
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
