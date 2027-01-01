//! CI 后台进程只接受当前会话的停止请求。磁盘上的 PID 不授予向进程发送信号的权限。
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, ErrorKind},
    net::Ipv4Addr,
    num::{NonZeroU16, NonZeroU32},
    path::{Path, PathBuf},
    process::{self, ExitStatus},
    time::Duration,
};

use clap::{Args, Subcommand};
use error2::prelude::*;
use nix::{
    errno::Errno,
    sys::{
        signal::kill,
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::Pid,
};
use nixcache_core::{
    diagnostic,
    json::{JsonError, from_slice},
};
use nixcache_ghcr::roles::Upload;
use reqwest::{Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use serde_json::to_vec;
use tokio::{
    process::Command,
    time::{error::Elapsed, sleep, timeout},
};

use super::{Args as Server, ProxyError, drain, error::proxy_error, prepare, shutdown_signal};
use crate::{
    artifact::{ArtifactError, write_new},
    command::Ticket,
    delegated::Supervisor,
    diagnostic::render,
    inputs::Inputs,
    stage::StageArgs,
};

const REGISTRATION: &str = "nixcache-proxy.pid";
const POLL: Duration = Duration::from_millis(100);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Worker {
    pid: NonZeroU32,
    port: NonZeroU16,
    build_targets: Option<PathBuf>,
}

impl Worker {
    fn marker(&self, dir: &Path, event: &str) -> PathBuf {
        dir.join(format!(
            "nixcache-proxy.{}.{}.{}",
            self.pid, self.port, event
        ))
    }

    fn alive(&self) -> Result<bool, CiError> {
        let raw = i32::try_from(self.pid.get()).map_err(|_| {
            ci_error::Invalid2 {
                field: "后台进程号",
            }
            .build()
        })?;
        let pid = Pid::from_raw(raw);
        // 单次命令的后台进程可能是当前进程的子进程，需回收僵尸。跨步骤只能检查存活。
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => Ok(true),
            Ok(_) => Ok(false),
            Err(Errno::ECHILD) => match kill(pid, None) {
                Ok(()) => Ok(true),
                Err(Errno::ESRCH) => Ok(false),
                Err(error) => Err(error.context(ci_error::Process2)),
            },
            Err(error) => Err(error.context(ci_error::Process2)),
        }
    }
}

pub(super) async fn host(
    directory: PathBuf,
    args: Server,
    ctx: &Inputs,
    grant: Option<Ticket<Upload>>,
) -> Result<(), ProxyError> {
    let address = args.bind.socket_addr();
    let Some(port) =
        NonZeroU16::new(address.port()).filter(|_| address.ip() == Ipv4Addr::LOCALHOST)
    else {
        return proxy_error::PersonalAddress2.fail();
    };
    let worker = Worker {
        pid: process::id().try_into().expect("Unix PID 非零"),
        port,
        build_targets: args.build_targets.clone(),
    };
    let stop = worker.marker(&directory, "stop");
    let shutdown = async move {
        tokio::select! {
            () = shutdown_signal() => {},
            () = async { while !stop.exists() { sleep(POLL).await; } } => {},
        }
    };
    let mut shutdown = Box::pin(shutdown);
    let (close, receiver) = tokio::sync::oneshot::channel();
    let serve = prepare(args, ctx, grant, None, async move {
        if receiver.await.is_err() {
            diagnostic!("代理控制器已关闭");
        }
    });
    tokio::select! {
        service = serve => {
            let service = service.attach()?;
            File::create_new(worker.marker(&directory,"ready")).context(proxy_error::ReadyFile2)?;
            tokio::pin!(service);
            tokio::select! {
                result = &mut service => result.attach()?,
                () = &mut shutdown => {
                    if close.send(()).is_err() { diagnostic!("代理已经结束"); }
                    service.await.attach()?;
                }
            }
        }
        () = &mut shutdown => {}
    }
    File::create_new(worker.marker(&directory, "stopped")).context(proxy_error::ReadyFile2)?;
    Ok(())
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum CiError {
    #[error2(display("缺少或无效的{field}"))]
    Invalid {
        field: &'static str,
        backtrace: Backtrace,
    },
    #[error2(display("已有代理会话或目标清单，拒绝覆盖"))]
    Conflict { backtrace: Backtrace },
    #[error2(display("缓存代理在就绪前退出"))]
    Exited { backtrace: Backtrace },
    #[error2(display("缓存代理异常退出，未确认正常关闭"))]
    Stopped { backtrace: Backtrace },
    #[error2(display("代理会话{action}超时"))]
    Timeout {
        action: &'static str,
        source: Elapsed,
        backtrace: Backtrace,
    },
    #[error2(display("读取代理健康状态失败，{source}"))]
    Health {
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("缓存代理未确认 /nix/store"))]
    Store { backtrace: Backtrace },
    #[error2(display("无法刷新全局索引，{source}"))]
    Refresh {
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("检查后台进程失败，{source}"))]
    Process { source: Errno, backtrace: Backtrace },
    #[error2(display("{action}失败，{source}"))]
    Io {
        action: &'static str,
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("无法解析代理登记，{source}"))]
    Decode { source: JsonError },
    #[error2(display("无法编码代理登记，{source}"))]
    Encode {
        source: serde_json::Error,
        backtrace: Backtrace,
    },
    #[error2(display("无法保存代理登记，{source}"))]
    Registration { source: ArtifactError },
    #[error2(display("排空构建通知失败，{source}"))]
    Drain { source: ProxyError },
    #[error2(display("受托命令退出，{status}"))]
    Command {
        status: ExitStatus,
        backtrace: Backtrace,
    },
}

impl CiError {
    pub(crate) fn public_message(&self) -> &'static str {
        match self {
            Self::Exited { .. } => "缓存代理在就绪前退出",
            Self::Health { .. } | Self::Store { .. } => "缓存代理未通过健康检查",
            Self::Refresh { .. } => "无法刷新全局索引，请检查缓存初始化和读取权限",
            Self::Stopped { .. } => "缓存代理异常退出",
            Self::Drain { .. } => "排空构建通知失败",
            Self::Conflict { .. } => "已有代理会话或目标清单，拒绝覆盖",
            Self::Timeout { .. } => "代理会话超时",
            Self::Command { .. } => "代理会话内命令未成功",
            Self::Invalid { .. }
            | Self::Process { .. }
            | Self::Io { .. }
            | Self::Decode { .. }
            | Self::Encode { .. }
            | Self::Registration { .. } => "无法建立或核实缓存代理会话",
        }
    }
}

#[derive(Debug, Args)]
pub struct ProxySession {
    #[arg(long)]
    directory: PathBuf,
    #[arg(long)]
    port: NonZeroU16,
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// 在向后台交付凭据前检查本次会话和目标清单。
    Prepare {
        #[arg(long,requires_all=["build_targets","digest"])]
        preload: bool,
        #[arg(long,requires_all=["input","system","signing"])]
        build_targets: Option<PathBuf>,
        #[arg(long, requires = "build_targets")]
        digest: Option<PathBuf>,
        #[arg(long, requires = "build_targets")]
        input: Option<PathBuf>,
        #[arg(long, requires = "build_targets")]
        signing: bool,
        #[arg(long, requires = "build_targets")]
        system: bool,
    },
    Preload {
        #[arg(long)]
        pid: NonZeroU32,
        #[arg(long)]
        build_targets: PathBuf,
    },
    Start {
        #[arg(long)]
        pid: NonZeroU32,
        #[arg(long)]
        build_targets: Option<PathBuf>,
    },
    Ready {
        #[arg(long)]
        build_targets: PathBuf,
    },
    Drain,
    Stop,
    Run {
        #[arg(long)]
        pid: NonZeroU32,
        #[arg(long)]
        build_targets: Option<PathBuf>,
        #[arg(last = true)]
        command: Vec<OsString>,
    },
}

fn nonempty(path: &Path) -> Result<(), CiError> {
    let data = fs::metadata(path).context(ci_error::Io2 {
        action: "读取构建输入",
    })?;
    if !data.is_file() || data.len() == 0 {
        return ci_error::Invalid2 {
            field: "构建输入文件",
        }
        .fail();
    }
    Ok(())
}

fn combine(primary: Result<(), CiError>, cleanup: Result<(), CiError>) -> Result<(), CiError> {
    if let Err(error) = primary {
        if let Err(other) = cleanup {
            diagnostic!("{}", render(&other));
        }
        return Err(error.attach());
    }
    cleanup.attach()
}

impl ProxySession {
    pub(crate) async fn run(self, ctx: &Inputs) -> Result<(), CiError> {
        let dir = self.directory.as_path();
        let registration = dir.join(REGISTRATION);
        let session = dir.join("nixcache-build");
        let port = self.port;
        let (worker, command) = match self.operation {
            Operation::Prepare {
                preload,
                build_targets,
                digest,
                input,
                ..
            } => {
                if registration.try_exists().context(ci_error::Io2 {
                    action: "检查代理登记",
                })? {
                    return ci_error::Conflict2.fail();
                }
                if let Some(input) = input {
                    nonempty(&input).attach()?;
                }
                if let Some(target) = build_targets {
                    if preload {
                        for path in [Some(target), digest].into_iter().flatten() {
                            if path.try_exists().context(ci_error::Io2 {
                                action: "检查预加载清单",
                            })? {
                                return ci_error::Conflict2.fail();
                            }
                        }
                    } else {
                        nonempty(&target).attach()?;
                    }
                    fs::create_dir_all(dir.join("nixcache-uploads")).context(ci_error::Io2 {
                        action: "创建上传目录",
                    })?;
                }
                fs::create_dir_all(dir.join("nixcache-metadata")).context(ci_error::Io2 {
                    action: "创建代理元数据目录",
                })?;
                StageArgs::proxy(dir, ctx, false);
                return Ok(());
            }
            Operation::Drain => return drain(&session).await.context(ci_error::Drain2),
            Operation::Stop => {
                let Some(worker) = registered(&registration).attach()? else {
                    return Ok(());
                };
                return worker.stop(dir, true).await.attach();
            }
            Operation::Ready { build_targets } => {
                let worker = registered(&registration)
                    .attach()?
                    .context(ci_error::Exited2)?;
                if worker.build_targets.as_ref() != Some(&build_targets) || worker.port != port {
                    return ci_error::Invalid2 {
                        field: "构建会话或端口",
                    }
                    .fail();
                }
                if let Err(error) = nonempty(&build_targets).attach() {
                    return combine(Err(error), worker.stop(dir, false).await.attach()).attach();
                }
                (worker, None)
            }
            Operation::Preload { pid, build_targets } => {
                Worker {
                    pid,
                    port,
                    build_targets: Some(build_targets),
                }
                .register(dir)
                .await
                .attach()?;
                return Ok(());
            }
            Operation::Start { pid, build_targets } => {
                let worker = Worker {
                    pid,
                    port,
                    build_targets,
                };
                worker.register(dir).await.attach()?;
                (worker, None)
            }
            Operation::Run {
                pid,
                build_targets,
                command,
            } => {
                let worker = Worker {
                    pid,
                    port,
                    build_targets,
                };
                worker.register(dir).await.attach()?;
                (worker, Some(command))
            }
        };
        let ready = timeout(Duration::from_mins(5), worker.ready(dir))
            .await
            .context(ci_error::Timeout2 {
                action: "等待就绪"
            })
            .and_then(|result| result.attach());
        if ready.is_err() {
            return combine(ready, worker.stop(dir, false).await.attach()).attach();
        }
        StageArgs::proxy(dir, ctx, true);
        if let Some(command) = command {
            let result = execute(command).await.attach();
            return combine(result, worker.stop(dir, true).await.attach()).attach();
        }
        Ok(())
    }
}

fn registered(path: &Path) -> Result<Option<Worker>, CiError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(from_slice(&bytes).context(ci_error::Decode2)?)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.context(ci_error::Io2 {
            action: "读取代理登记",
        })),
    }
}

impl Worker {
    async fn register(&self, dir: &Path) -> Result<(), CiError> {
        let registration = to_vec(self).context(ci_error::Encode2).and_then(|body| {
            write_new(&dir.join(REGISTRATION), &body).context(ci_error::Registration2)
        });
        // 并发启动时只有一个后台进程可以取得登记，失败方不得清除其他进程的登记。
        if registration.is_err() {
            return combine(
                registration,
                self.shutdown(dir, false, false).await.attach(),
            )
            .attach();
        }
        Ok(())
    }

    async fn ready(&self, dir: &Path) -> Result<(), CiError> {
        let ready = self.marker(dir, "ready");
        loop {
            if !self.alive().attach()? {
                return ci_error::Exited2.fail();
            }
            if ready.try_exists().context(ci_error::Io2 {
                action: "核实代理就绪",
            })? {
                break;
            }
            sleep(POLL).await;
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(120))
            .build()
            .context(ci_error::Health2)?;
        let info = client
            .get(format!("http://127.0.0.1:{}/nix-cache-info", self.port))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .context(ci_error::Health2)?
            .bytes()
            .await
            .context(ci_error::Health2)?;
        if !info
            .split(|byte| *byte == b'\n')
            .any(|line| line.trim_ascii_end() == b"StoreDir: /nix/store")
        {
            return ci_error::Store2.fail();
        }
        if self.build_targets.is_some() {
            return nonempty(&dir.join("nixcache-build/hook")).attach();
        }
        client
            .post(format!("http://127.0.0.1:{}/_refresh", self.port))
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .context(ci_error::Refresh2)?;
        Ok(())
    }

    async fn stop(&self, dir: &Path, check: bool) -> Result<(), CiError> {
        let session = dir.join("nixcache-build");
        let drained = if check
            && self.build_targets.is_some()
            && (session.join("hook").exists() || self.marker(dir, "ready").exists())
        {
            drain(&session).await.context(ci_error::Drain2)
        } else {
            Ok(())
        };
        let result = self.shutdown(dir, check, true).await.attach();
        combine(drained, result).attach()
    }

    async fn shutdown(&self, dir: &Path, check: bool, registered: bool) -> Result<(), CiError> {
        let stop = self.marker(dir, "stop");
        let stopped = self.marker(dir, "stopped");
        if self.alive().attach()? {
            if let Err(error) = File::create_new(&stop)
                && error.kind() != ErrorKind::AlreadyExists
            {
                return Err(error.context(ci_error::Io2 {
                    action: "请求代理关闭",
                }));
            }
            timeout(Duration::from_mins(2), async {
                while !stopped.exists() && self.alive().attach()? {
                    sleep(POLL).await;
                }
                Ok(())
            })
            .await
            .context(ci_error::Timeout2 { action: "停止" })?
            .attach()?;
        }
        let success = stopped.try_exists().context(ci_error::Io2 {
            action: "核实代理退出",
        })?;
        let registration = registered.then(|| dir.join(REGISTRATION));
        for path in [stop, stopped, self.marker(dir, "ready")]
            .into_iter()
            .chain(registration)
        {
            if let Err(error) = fs::remove_file(path)
                && error.kind() != ErrorKind::NotFound
            {
                return Err(error.context(ci_error::Io2 {
                    action: "清理代理登记",
                }));
            }
        }
        if check && !success {
            return ci_error::Stopped2.fail();
        }
        Ok(())
    }
}

async fn execute(command: Vec<OsString>) -> Result<(), CiError> {
    let Some((program, args)) = command.split_first() else {
        return ci_error::Invalid2 {
            field: "代理会话内执行的命令",
        }
        .fail();
    };
    let mut config = env::var_os("NIX_CONFIG").unwrap_or_default();
    config.push("\nconnect-timeout = 120\nnarinfo-cache-negative-ttl = 0");
    let supervisor = Supervisor::new().context(ci_error::Io2 {
        action: "监听受托命令信号",
    })?;
    let mut child = Command::new(program)
        .args(args)
        .env("NIX_CONFIG", config)
        .spawn()
        .context(ci_error::Io2 {
            action: "执行受托命令",
        })?;
    let status = supervisor.wait(&mut child).await.context(ci_error::Io2 {
        action: "等待受托命令",
    })?;
    if !status.success() {
        return ci_error::Command2 { status }.fail();
    }
    Ok(())
}
