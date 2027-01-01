//! 个人设备的调用边界。受托命令与代理、辅助程序和后置检查分别记录结果。
mod client;
mod command;
mod temporary;

use std::{
    ffi::OsString,
    fs::File,
    io::{self, BufRead, BufReader},
    num::NonZeroU16,
    path::{Path, PathBuf},
    process::ExitStatus,
    time::Duration,
};

use clap::Args;
pub use client::BeforeBuild;
use client::Endpoint;
use error2::prelude::*;
use nixcache_core::{PublicKey, Repository, diagnostic, json::JsonError, local_notice};
use nixcache_ghcr::ContentDigest;
use reqwest::{StatusCode, Url};
pub use temporary::ExecTemporary;
use temporary::Temporary;
use tokio::time::{error::Elapsed, sleep};

use super::{ProxyError, personal};
use crate::{diagnostic::render, inputs::Inputs, options::CliError};

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum ControlError {
    #[error2(display("受托命令退出，{status}"))]
    Command {
        status: ExitStatus,
        backtrace: Backtrace,
    },
    #[error2(display("辅助命令 {name} 失败，{status}"))]
    Auxiliary {
        name: &'static str,
        status: ExitStatus,
        backtrace: Backtrace,
    },
    #[error2(display("{action}失败，{source}"))]
    Io {
        action: &'static str,
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("缺少或无效的{field}"))]
    Invalid {
        field: &'static str,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Cli { source: CliError },
    #[error2(display("Nix daemon 未能确认信任当前用户，请核对 trusted-users 和 UID"))]
    Trust { backtrace: Backtrace },
    #[error2(display("Nix daemon 返回的信任状态无效"))]
    StoreInfo { source: JsonError },
    #[error2(display("无法核实目标完整闭包，未允许本地编译。{source}"))]
    Closure { source: Box<ControlError> },
    #[error2(display("生产公钥与项目信任不符，拒绝回源或编译"))]
    PublicKey { backtrace: Backtrace },
    #[error2(display("读取本地代理认证文件失败，{source}"))]
    ReadNetrc {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("无法读到有效的本地代理认证记录"))]
    Netrc { backtrace: Backtrace },
    #[error2(display("本地代理{action}失败，{source}"))]
    Request {
        action: &'static str,
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("本地代理{action}返回 HTTP {status}"))]
    Http {
        action: &'static str,
        status: StatusCode,
        backtrace: Backtrace,
    },
    #[error2(display("临时代理在两分钟内未就绪"))]
    Startup {
        source: Elapsed,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Proxy { source: ProxyError },
    #[error2(display("命令已成功，无法核实本次代理状态。{source}"))]
    After { source: Box<ControlError> },
    #[error2(display("命令已成功，常驻代理尚未就绪。请检查用户服务及凭据。{source}"))]
    Handover { source: Box<ControlError> },
}

impl ControlError {
    fn can_retry(&self) -> bool {
        match self {
            Self::Proxy { source, .. } => source.can_retry(),
            Self::Http { .. }
            | Self::Request { .. }
            | Self::Netrc { .. }
            | Self::ReadNetrc { .. }
            | Self::Startup { .. } => true,
            Self::Command { .. }
            | Self::Io { .. }
            | Self::Auxiliary { .. }
            | Self::Cli { .. }
            | Self::Invalid { .. }
            | Self::Trust { .. }
            | Self::StoreInfo { .. }
            | Self::Closure { .. }
            | Self::PublicKey { .. }
            | Self::After { .. }
            | Self::Handover { .. } => false,
        }
    }
}

fn upstream(value: &str) -> Result<Url, ControlError> {
    if !value.chars().any(char::is_whitespace)
        && !value.contains('#')
        && let Ok(url) = Url::parse(value)
        && url.scheme() == "https"
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
    {
        Ok(url)
    } else {
        control_error::Invalid2 {
            field: "HTTPS 上游地址",
        }
        .fail()
    }
}

#[derive(Args, Debug)]
struct Profile {
    #[arg(long)]
    repo: Repository,
    #[arg(long, value_parser=upstream)]
    upstream: Url,
    #[arg(long)]
    service_port: NonZeroU16,
    #[arg(long)]
    native_nix: PathBuf,
    #[arg(long)]
    failure_directory: Option<PathBuf>,
}

#[derive(Args, Debug, Default)]
struct Options {
    /// 仅允许私有缓存，不提供回源选项
    #[arg(long)]
    private_only: bool,
    /// 只对预取和受托命令使用 sudo
    #[arg(long)]
    sudo: bool,
    /// 只用官方缓存时必须预先核实的输出闭包
    #[arg(long)]
    require: Vec<String>,
    /// 禁止凭据交互和故障菜单
    #[arg(long)]
    non_interactive: bool,
}

#[derive(Args, Debug)]
pub struct Exec {
    #[command(flatten)]
    profile: Profile,
    #[command(flatten)]
    options: Options,
    #[arg(last = true, required = true, num_args = 1..)]
    command: Vec<OsString>,
}

#[derive(Args, Debug)]
pub struct GuardNix {
    #[command(flatten)]
    profile: Profile,
    #[arg(last = true)]
    args: Vec<OsString>,
}

impl GuardNix {
    pub(crate) async fn run(self, ctx: &Inputs) -> Result<(), ControlError> {
        if !command::protected(&self.args) {
            return command::passthrough(&self.profile.native_nix, self.args).attach();
        }
        let mut command = self.args;
        command.insert(0, self.profile.native_nix.as_os_str().to_owned());
        Exec {
            profile: self.profile,
            options: Options::default(),
            command,
        }
        .run(ctx)
        .await
        .attach()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Proxy,
    Copy,
    Build,
    Stop,
}

fn ask(prompt: &'static str) -> Result<String, ControlError> {
    local_notice!("{prompt}");
    let tty = File::open("/dev/tty").context(control_error::Io2 {
        action: "打开控制终端",
    })?;
    let mut line = String::new();
    BufReader::new(tty)
        .read_line(&mut line)
        .context(control_error::Io2 {
            action: "读取控制终端",
        })?;
    if !line.ends_with('\n') || line.trim().is_empty() {
        return control_error::Invalid2 {
            field: "终端输入，已停止",
        }
        .fail();
    }
    Ok(line.trim().to_owned())
}

impl Exec {
    pub(crate) async fn run(self, ctx: &Inputs) -> Result<(), ControlError> {
        self.execute(None, ctx).await.attach()
    }

    fn choose(&self, after_failure: bool) -> Result<Choice, ControlError> {
        if after_failure {
            local_notice!("命令已返回错误。选择继续会重新执行本次命令。");
        }
        let answer = if self.options.private_only {
            ask("输入 r 重试私有缓存，其他输入退出").attach()?
        } else {
            ask("输入 r 重试、c 只用官方缓存、b 官方缓存并允许本地编译，其他输入退出").attach()?
        };
        Ok(match answer.as_str() {
            "r" => Choice::Proxy,
            "c" if !self.options.private_only => Choice::Copy,
            "b" if !self.options.private_only => Choice::Build,
            _ => Choice::Stop,
        })
    }

    async fn execute(
        self,
        mut temporary: Option<Temporary>,
        ctx: &Inputs,
    ) -> Result<(), ControlError> {
        let key = ctx.public_key().context(control_error::Cli2)?;
        if !self.profile.native_nix.is_absolute()
            || self.command.first().is_none_or(|s| s.is_empty())
        {
            return control_error::Invalid2 {
                field: "原生 Nix 绝对路径或受托命令",
            }
            .fail();
        }
        if !self.options.sudo {
            self.require_trust().await.attach()?;
        }
        let index = personal::directory(&self.profile.repo).context(control_error::Proxy2)?;
        let mut choice = Choice::Proxy;
        let mut previous = None;
        loop {
            let result = match choice {
                Choice::Proxy => self
                    .attempt(&index, key, temporary.as_mut(), &mut previous, ctx)
                    .await
                    .attach(),
                Choice::Copy | Choice::Build => {
                    self.invoke(key, None, choice, &mut previous).await.attach()
                }
                Choice::Stop => unreachable!("退出选择在保留原错误后立即返回"),
            };
            match result {
                Ok(()) => break,
                Err(error) => {
                    if self.options.non_interactive
                        || !error.can_retry()
                        || choice != Choice::Proxy
                        || temporary.as_ref().is_some_and(|t| t.snapshot.is_some())
                        || previous.is_some_and(|s| s.code().is_none())
                    {
                        return preserve(previous, error).attach();
                    }
                    diagnostic!("{}", render(&error));
                    choice = match self.choose(previous.is_some()).attach() {
                        Ok(Choice::Stop) => return preserve(previous, error).attach(),
                        Ok(choice) => choice,
                        Err(input) => return preserve(previous, input).attach(),
                    };
                }
            }
        }
        if let Some(t) = temporary
            && t.wait_for_service
        {
            self.handover(&index, key, &t)
                .await
                .context(control_error::Handover2)?;
        }
        Ok(())
    }

    async fn attempt(
        &self,
        index: &Path,
        key: &PublicKey,
        temporary: Option<&mut Temporary>,
        status: &mut Option<ExitStatus>,
        ctx: &Inputs,
    ) -> Result<(), ControlError> {
        let (port, service, pin, directory) = match temporary {
            Some(config) => {
                let worker = config
                    .start(&self.profile, self.options.non_interactive, ctx)
                    .await
                    .attach()?;
                (config.port, Some(worker), config.snapshot.as_ref(), None)
            }
            None => (
                self.profile.service_port,
                None,
                None,
                self.profile.failure_directory.as_deref(),
            ),
        };
        let result = match Endpoint::new(index, port, true).attach() {
            Ok(client) => {
                let result = self
                    .through_proxy(&client, key, pin, directory, status)
                    .await
                    .attach();
                client.close().await;
                result
            }
            Err(error) => Err(error),
        };
        if let Some(worker) = service {
            worker.stop().await;
        }
        result
    }

    async fn through_proxy(
        &self,
        client: &Endpoint,
        key: &PublicKey,
        pin: Option<&ContentDigest>,
        failure_dir: Option<&Path>,
        status: &mut Option<ExitStatus>,
    ) -> Result<(), ControlError> {
        client.verify(key, pin, failure_dir).await.attach()?;
        let mut current = None;
        let result = self
            .invoke(key, Some(client), Choice::Proxy, &mut current)
            .await
            .attach();
        let Some(exit) = current else {
            return result;
        };
        *status = Some(exit);
        let interactive = exit.success() && !self.options.non_interactive && pin.is_none();
        let check = client.status(pin, failure_dir, interactive).await.attach();
        if exit.success() {
            return check.context(control_error::After2);
        }
        // 命令失败不意味着代理故障。先读本次状态，避免刷新掩盖已知的完整性错误。
        check?;
        if exit.code().is_some() {
            client.verify(key, pin, failure_dir).await.attach()?;
        }
        result
    }

    async fn handover(
        &self,
        index: &Path,
        key: &PublicKey,
        temporary: &Temporary,
    ) -> Result<(), ControlError> {
        let client = Endpoint::new(index, self.profile.service_port, false).attach()?;
        // 等待服务管理器两轮 15 秒重启。一次性 PAT 不转交给常驻服务。
        let mut attempts = temporary.service_attempts();
        loop {
            match client
                .verify(
                    key,
                    temporary.snapshot.as_ref(),
                    self.profile.failure_directory.as_deref(),
                )
                .await
                .attach()
            {
                Ok(()) => {
                    local_notice!("常驻代理已验证。");
                    return Ok(());
                }
                Err(error) if attempts > 1 && error.can_retry() => {
                    diagnostic!("{}", render(&error));
                    attempts = attempts.saturating_sub(1);
                    sleep(Duration::from_secs(1)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn preserve(previous: Option<ExitStatus>, error: ControlError) -> Result<(), ControlError> {
    if let Some(status) = previous.filter(|s| !s.success()) {
        if matches!(error, ControlError::Command { .. }) {
            return Err(error).attach();
        }
        diagnostic!("{}", render(&error));
        return control_error::Command2 { status }.fail();
    }
    Err(error).attach()
}
