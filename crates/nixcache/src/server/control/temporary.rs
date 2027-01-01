//! 临时代理在同一进程内启动，读令牌期间不计启动超时，绑定失败绝不接管既有会话。
use std::{
    future::pending,
    num::{NonZeroU16, NonZeroU32},
    path::PathBuf,
    time::Duration,
};

use clap::{Args, ValueEnum};
use error2::prelude::*;
use nixcache_core::{diagnostic, local_notice};
use nixcache_ghcr::ContentDigest;
use tokio::{spawn, task::JoinHandle, time::timeout};

use super::{ControlError, Exec, Profile, ask, control_error};
use crate::{
    diagnostic::render,
    inputs::Inputs,
    options::{CachePolicyArgs, OciTargetArgs, ReadTokenArgs, ServerBindArgs},
    server::{
        Args as Server, AuthArgs, ProxyError, Segments, authenticate, error::proxy_error, personal,
        prepare,
    },
};

const CREDENTIAL_HELP: &str = "请准备本机独立的 GitHub PAT，只授予 read:packages 权限。
  stored     读取系统凭据库中已保存的 PAT，保留现有代理会话。
  login      隐藏输入 PAT，验证后写入系统凭据库。
             会撤销旧代理会话，可能中断正在进行的下载。
  temporary  隐藏输入 PAT，仅供本次临时代理使用，不写入系统凭据库。
             常驻代理仍需单独配置凭据。";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Credentials {
    Stored,
    Login,
    Temporary,
}

#[derive(Args, Debug)]
#[command(after_help=CREDENTIAL_HELP)]
pub struct ExecTemporary {
    #[command(flatten)]
    exec: Exec,
    #[arg(long)]
    temporary_port: NonZeroU16,
    #[arg(long)]
    segments: Option<Segments>,
    #[arg(long)]
    partial_dir: Option<PathBuf>,
    #[arg(long)]
    disk_limit_mib: Option<NonZeroU32>,
    #[arg(long)]
    partial_ttl_hours: Option<NonZeroU32>,
    #[arg(long)]
    credentials: Option<Credentials>,
    /// 命令成功后还要核实常驻服务
    #[arg(long)]
    wait_for_service: bool,
    /// 固定生产清单，命令前后必须重新核实
    #[arg(long, value_parser=ContentDigest::parse)]
    snapshot_digest: Option<ContentDigest>,
}

enum Storage {
    Memory,
    Disk {
        directory: PathBuf,
        limit: NonZeroU32,
        ttl: NonZeroU32,
    },
}

pub(super) struct Temporary {
    pub(super) port: NonZeroU16,
    pub(super) snapshot: Option<ContentDigest>,
    pub(super) wait_for_service: bool,
    credentials: Credentials,
    storage: Storage,
}

impl ExecTemporary {
    pub(crate) async fn run(self, ctx: &Inputs) -> Result<(), ControlError> {
        if self.temporary_port == self.exec.profile.service_port {
            return control_error::Invalid2 {
                field: "独立的临时代理端口",
            }
            .fail();
        }
        let silent = self.exec.options.non_interactive;
        if silent && self.credentials != Some(Credentials::Stored) {
            return control_error::Invalid2 {
                field: "非交互凭据方式，必须指定 --credentials stored",
            }
            .fail();
        }
        let prompt = |field| {
            if silent {
                control_error::Invalid2 { field }.fail()
            } else {
                ask(field).attach()
            }
        };
        let segments = match self.segments {
            Some(mode) => mode,
            None => Segments::from_str(&prompt("分段方式 memory 或 disk").attach()?, false)
                .map_err(|_| {
                    control_error::Invalid2 {
                        field: "分段方式"
                    }
                    .build()
                })?,
        };
        let number = |original: Option<NonZeroU32>, field| match original {
            Some(value) => Ok(value),
            None => prompt(field)
                .attach()?
                .parse()
                .map_err(|_| control_error::Invalid2 { field }.build()),
        };
        let storage = match segments {
            Segments::Memory => {
                if self.partial_dir.is_some()
                    || self.disk_limit_mib.is_some()
                    || self.partial_ttl_hours.is_some()
                {
                    return Err(proxy_error::UnexpectedDiskSettings2
                        .build()
                        .context(control_error::Proxy2));
                }
                Storage::Memory
            }
            Segments::Disk => {
                let directory = match self.partial_dir {
                    Some(dir) => dir,
                    None => PathBuf::from(prompt("分段目录的绝对路径").attach()?),
                };
                if !directory.is_absolute() {
                    return Err(proxy_error::RelativePartialDir2
                        .build()
                        .context(control_error::Proxy2));
                }
                Storage::Disk {
                    directory,
                    limit: number(self.disk_limit_mib, "所有未完成归档共用的上限，单位 MiB")
                        .attach()?,
                    ttl: number(self.partial_ttl_hours, "闲置残片保留时间，单位小时").attach()?,
                }
            }
        };
        let credentials = match self.credentials {
            Some(source) => source,
            None => {
                local_notice!("{CREDENTIAL_HELP}");
                Credentials::from_str(
                    &prompt("请输入凭据方式 stored、login 或 temporary").attach()?,
                    false,
                )
                .map_err(|_| {
                    control_error::Invalid2 {
                        field: "凭据方式"
                    }
                    .build()
                })?
            }
        };
        let config = Temporary {
            port: self.temporary_port,
            snapshot: self.snapshot_digest,
            wait_for_service: self.wait_for_service,
            credentials,
            storage,
        };
        self.exec.execute(Some(config), ctx).await.attach()
    }
}

pub(super) struct Worker(JoinHandle<Result<(), ProxyError>>);

impl Worker {
    pub(super) async fn stop(self) {
        self.0.abort();
        match self.0.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => diagnostic!("{}", render(&error)),
            Err(error) if error.is_cancelled() => {}
            Err(error) => diagnostic!("{}", render(&error.context(proxy_error::Join2))),
        }
    }
}

impl Temporary {
    pub(super) fn service_attempts(&self) -> u8 {
        if self.credentials == Credentials::Temporary {
            1
        } else {
            30
        }
    }

    pub(super) async fn start(
        &mut self,
        profile: &Profile,
        non_interactive: bool,
        ctx: &Inputs,
    ) -> Result<Worker, ControlError> {
        let oci = OciTargetArgs::from_target(Some(&profile.repo)).context(control_error::Cli2)?;
        let token = match self.credentials {
            Credentials::Login => {
                authenticate(AuthArgs::login(oci.clone()), ctx)
                    .await
                    .context(control_error::Proxy2)?;
                // 登录已保存、回读并撤销旧会话。重试时不能重复执行这些操作。
                self.credentials = Credentials::Stored;
                None
            }
            Credentials::Stored => None,
            Credentials::Temporary => Some(
                personal::prompt_token()
                    .context(control_error::Proxy2)?
                    .credentials(),
            ),
        };
        let (segments, partial_dir, disk_limit_mib, partial_ttl_hours) = match &self.storage {
            Storage::Memory => (Segments::Memory, None, None, None),
            Storage::Disk {
                directory,
                limit,
                ttl,
            } => (
                Segments::Disk,
                Some(directory.clone()),
                Some(*limit),
                Some(*ttl),
            ),
        };
        let args = Server {
            oci,
            bind: ServerBindArgs::loopback(self.port),
            cache: CachePolicyArgs {
                upstream: Some(profile.upstream.as_str().trim_end_matches('/').to_owned()),
                baseline_ttl: None,
            },
            auth: ReadTokenArgs::Stored,
            personal: true,
            non_interactive,
            snapshot_digest: self.snapshot.clone(),
            segments: Some(segments),
            partial_dir,
            disk_limit_mib,
            partial_ttl_hours,
            github_token_tty: false,
            token_read_file: None,
            ready_file: None,
            ci_directory: None,
            failure_directory: None,
            build_targets: None,
            build_session: None,
            signing_key_stdin: false,
            signing_key_file: None,
            receipt_ttl_hours: None,
            system: None,
            build_targets_sha256_file: None,
        };
        let service = timeout(
            Duration::from_secs(120),
            prepare(args, ctx, None, token, pending()),
        )
        .await
        .context(control_error::Startup2)?
        .context(control_error::Proxy2)?;
        Ok(Worker(spawn(service)))
    }
}
