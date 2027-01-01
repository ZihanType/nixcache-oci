use std::{
    collections::HashMap,
    fs::File,
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::Duration,
};

use axum::Extension;
use error2::prelude::*;
use nixcache_core::{
    IndexEntry, PublicKey, Repository, StoreHash, SystemArch, diagnostic, runtime_info,
};
use nixcache_ghcr::{
    ContentDigest, OciClient, RegistryCredentials, ReqwestTransport, reader, roles::Upload,
};
use reqwest::{Client, redirect::Policy};
use tokio::{net::TcpListener, signal::ctrl_c};

use crate::{
    BuilderError,
    command::Ticket,
    error::builder_error,
    init::check_private_package,
    inputs::Inputs,
    options::{
        CachePolicyArgs, DEFAULT_SERVER_LISTEN, OciTargetArgs, ReadTokenArgs, ServerBindArgs,
    },
    production::Production,
    registry::Access,
    server::error::proxy_error,
};

#[cfg(unix)]
mod build;
#[cfg(unix)]
pub use build::{Build, capture, drain, notify_nix_build};

mod ci;
pub use ci::{CiError, ProxySession};
mod control;
pub use control::{BeforeBuild, ControlError, Exec, ExecTemporary, GuardNix};
mod download;
mod error;
mod health;
mod status;
pub use status::Check;
mod index;
mod journal;
mod live;
mod partial;
mod personal;
mod proxy;

use download::Downloads;
pub use error::ProxyError;
use error::ProxyIndexError;
pub(crate) use error::ServerCause;
use health::ReadHealth;
use index::CacheIndex;
use live::LiveIndex;
use partial::Store;
use personal::Session;
pub use personal::{AuthArgs, CacheArgs, authenticate, clean};
use proxy::{AppState, create_router};

#[derive(clap::Args, Debug)]
pub struct Args {
    #[command(flatten)]
    oci: OciTargetArgs,

    #[command(flatten)]
    bind: ServerBindArgs,

    #[command(flatten)]
    auth: ReadTokenArgs,

    #[command(flatten)]
    cache: CachePolicyArgs,

    /// 当前作业的专用目录。绑定完成后向本次控制器登记就绪，按会话请求关闭。
    #[arg(long, conflicts_with = "personal")]
    ci_directory: Option<PathBuf>,

    /// CI 的本轮构建目标清单，启动时按本机派生图核对选定输出。
    #[cfg(unix)]
    #[arg(long, requires_all = ["build_session","receipt_ttl_hours"], conflicts_with_all = ["personal", "snapshot_digest"])]
    pub(crate) build_targets: Option<PathBuf>,
    /// 自签发起允许复用构建回执的小时数
    #[arg(long, requires = "build_targets")]
    receipt_ttl_hours: Option<NonZeroU32>,

    /// CI 的新建私有目录，保存钩子入口与已核准路径明细。
    #[cfg(unix)]
    #[arg(long, requires = "build_targets", conflicts_with = "personal")]
    build_session: Option<PathBuf>,

    /// 仅 CI 会话允许通过标准输入交付签名材料，不放入钩子或构建环境。
    #[cfg(unix)]
    #[arg(long, requires = "build_targets", conflicts_with = "personal")]
    signing_key_stdin: bool,

    /// 固定生产清单摘要。刷新只重新核实原快照，不跟随最新标签。
    #[arg(long,value_parser=ContentDigest::parse)]
    snapshot_digest: Option<ContentDigest>,

    /// 仅监听本机，使用个人 GHCR 只读凭据，生成独立的本地 netrc
    #[arg(long, required_if_eq("github_token_stored", "true"))]
    personal: bool,
    /// 仅保留本机安全故障摘要，不记录外部原文和凭据
    #[arg(long, requires = "personal")]
    failure_directory: Option<PathBuf>,

    /// 构建代理登记的平台
    #[arg(long, requires = "build_targets")]
    system: Option<SystemArch>,
    #[arg(long, requires = "build_targets")]
    build_targets_sha256_file: Option<PathBuf>,
    #[arg(long, requires = "build_targets", conflicts_with = "signing_key_stdin")]
    signing_key_file: Option<PathBuf>,

    /// 仅在可保证无交互时读取系统凭据，授权失败立即退出
    #[arg(long, requires = "personal")]
    non_interactive: bool,

    /// 从控制终端隐藏读取一次性 GHCR 只读令牌，不写入凭据库
    #[arg(long, requires = "personal", conflicts_with_all = [
        "github_token_file", "github_token_stdin", "github_token_stored",
        "registry_username", "non_interactive"
    ])]
    github_token_tty: bool,

    /// 输入已完成的空标记，供包装器开始计时。此时尚未核实远端权限
    #[arg(long, requires_all = ["github_token_tty", "ready_file"])]
    token_read_file: Option<PathBuf>,

    /// 启动脚本为本次调用指定的就绪文件，在绑定并取得凭据后独占创建
    #[arg(long, requires = "personal")]
    ready_file: Option<PathBuf>,

    /// 个人代理必须选择分段保存方式，CI 代理使用普通传输
    #[arg(
        long,
        value_enum,
        requires = "personal",
        required_if_eq("personal", "true")
    )]
    segments: Option<Segments>,

    /// 目录模式的绝对路径，可指向内存盘
    #[arg(long, requires = "segments", required_if_eq("segments", "disk"))]
    partial_dir: Option<PathBuf>,

    /// 目录模式下所有未完成归档共用的配额，单位 MiB
    #[arg(long, requires = "segments", required_if_eq("segments", "disk"))]
    disk_limit_mib: Option<NonZeroU32>,

    /// 目录模式下闲置残片的保留时间，单位小时
    #[arg(long, requires = "segments", required_if_eq("segments", "disk"))]
    partial_ttl_hours: Option<NonZeroU32>,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Segments {
    Memory,
    Disk,
}

struct Directory<'a> {
    parent: &'a Path,
    limit_mib: NonZeroU32,
    ttl_hours: NonZeroU32,
}

impl Args {
    // 在监听端口和读取凭据之前验证参数，避免把配置错误当作目录暂时不可用。
    fn directory(&self) -> Result<Option<Directory<'_>>, ProxyError> {
        match (
            self.segments,
            self.partial_dir.as_deref(),
            self.disk_limit_mib,
            self.partial_ttl_hours,
        ) {
            (Some(Segments::Disk), Some(parent), Some(limit_mib), Some(ttl_hours)) => {
                if !parent.is_absolute() {
                    return proxy_error::RelativePartialDir2.fail();
                }
                Ok(Some(Directory {
                    parent,
                    limit_mib,
                    ttl_hours,
                }))
            }
            (Some(Segments::Disk), ..) => proxy_error::MissingDiskSettings2.fail(),
            (_, None, None, None) => Ok(None),
            _ => proxy_error::UnexpectedDiskSettings2.fail(),
        }
    }
}

async fn shutdown_signal() {
    #[cfg(not(unix))]
    use std::future;

    #[cfg(unix)]
    use tokio::signal::unix::{SignalKind, signal};

    let ctrl_c = async {
        ctrl_c().await.expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal(SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    runtime_info!("正在关闭缓存代理");
}

/// 列表和探针与代理核对同一份完整生产快照。
pub(crate) async fn read_index(
    oci: &OciClient<ReqwestTransport>,
    key: PublicKey,
) -> Result<HashMap<StoreHash, IndexEntry>, BuilderError> {
    check_private_package(oci).await.attach()?;
    let snapshot = Production::load(oci, &key, None).await.attach()?;
    let (entries, _, _) = snapshot.into_views();
    Ok(entries
        .iter()
        .map(|(hash, entry)| (hash.clone(), entry.as_ref().clone()))
        .collect())
}

pub async fn list_index(
    repo: &Repository,
    registry: &str,
    non_interactive: bool,
    auth: &ReadTokenArgs,
    ctx: &Inputs,
) -> Result<HashMap<StoreHash, IndexEntry>, BuilderError> {
    let key = ctx.public_key().context(builder_error::Cli2)?.to_owned();
    let credentials = match auth {
        ReadTokenArgs::Explicit(token) => {
            token.resolve_credentials().context(builder_error::Cli2)?
        }
        ReadTokenArgs::Stored => personal::stored(repo, non_interactive)
            .context(builder_error::Credentials2)?
            .credentials(),
    };
    let oci = reader(registry, repo, credentials, ctx.transport()).context(builder_error::Oci2)?;
    read_index(&oci, key).await.attach()
}

pub(crate) async fn run(
    args: Args,
    ctx: &Inputs,
    grant: Option<Ticket<Upload>>,
) -> Result<(), ProxyError> {
    if let Some(directory) = args.ci_directory.clone() {
        return ci::host(directory, args, ctx, grant).await.attach();
    }
    let service = prepare(args, ctx, grant, None, shutdown_signal())
        .await
        .attach()?;
    service.await.attach()
}

// 先绑定端口、核实生产索引并持有独占会话，临时代理无须轮询就绪文件或解释子进程退出码。
async fn prepare<F: Future<Output = ()> + Send + 'static>(
    args: Args,
    ctx: &Inputs,
    grant: Option<Ticket<Upload>>,
    token: Option<RegistryCredentials>,
    shutdown: F,
) -> Result<impl Future<Output = Result<(), ProxyError>> + Send + use<F>, ProxyError> {
    let directory = args.directory().attach()?;
    #[cfg(unix)]
    if args.signing_key_stdin
        && matches!(&args.auth, ReadTokenArgs::Explicit(token) if token.pipe())
    {
        return proxy_error::DuplicateStdin2.fail();
    }
    let pinned = args.snapshot_digest.clone();
    let (repo, registry) = args.oci.resolve().context(proxy_error::Cli2)?;
    let addr = args.bind.socket_addr();
    let port = addr.port();
    if args.personal && (addr.ip() != DEFAULT_SERVER_LISTEN || port == 0) {
        return proxy_error::PersonalAddress2.fail();
    }
    let key = ctx.public_key().context(proxy_error::Cli2)?.to_owned();
    let entered = if args.github_token_tty {
        if args.token_read_file.is_some() && args.token_read_file == args.ready_file {
            return proxy_error::NotificationConflict2.fail();
        }
        // 输入时不占用端口。只有终端已恢复才能允许包装器开始计算启动超时。
        let secrets = personal::prompt_token().attach()?;
        if let Some(path) = &args.token_read_file {
            File::create_new(path).context(proxy_error::ReadyFile2)?;
        }
        Some(secrets.credentials())
    } else {
        token
    };
    let listener = TcpListener::bind(addr).await.context(proxy_error::Bind2)?;
    let index_dir = args
        .personal
        .then(|| personal::directory(&repo).attach())
        .transpose()?;
    let credentials = if let Some(entered) = entered {
        entered
    } else {
        match &args.auth {
            ReadTokenArgs::Stored => personal::proxy_secrets(&repo, args.non_interactive)
                .attach()?
                .credentials(),
            ReadTokenArgs::Explicit(token) if args.personal && token.pipe() => {
                personal::from_pipe().attach()?.credentials()
            }
            ReadTokenArgs::Explicit(token) => {
                token.resolve_credentials().context(proxy_error::Cli2)?
            }
        }
    };
    let store = directory.and_then(|directory| {
        let limit = u64::from(directory.limit_mib.get())
            .checked_mul(1 << 20)
            .expect("u32 MiB 换算为字节最多 52 位");
        let ttl = Duration::from_hours(u64::from(directory.ttl_hours.get()));
        #[expect(
            clippy::disallowed_methods,
            reason = "落盘失败已通过 inspect_err 记录完整诊断，随后仅启用进程内重试"
        )]
        let store = Store::new(index_dir.as_deref()?, directory.parent, limit, ttl)
            .attach()
            .inspect_err(|error| {
                diagnostic!(
                    "分段目录不可用，仅在进程内重试\n{}",
                    error.backtrace().error_message()
                )
            })
            .ok();
        store
    });
    let upstream_caches = args.cache.resolve_upstream_list();
    let baseline_ttl = args.cache.resolve_baseline_ttl();

    runtime_info!("启动缓存代理，上游数量 {}", upstream_caches.len());

    #[cfg(unix)]
    let uploading = args.build_targets.is_some();

    #[cfg(not(unix))]
    let uploading = false;

    let writer = grant
        .map(|ticket| {
            Access::open(
                ticket,
                &registry,
                &repo,
                credentials.clone(),
                ctx.transport(),
            )
        })
        .transpose()
        .context(proxy_error::Oci2)?;
    let mut official = Client::builder().redirect(Policy::none());
    let oci = if let Some(write) = &writer {
        (**write).clone()
    } else if args.segments.is_some() {
        // 分段使用独立的 HTTP/1.1 连接，避免 HTTP/2 单连接中断牵连所有分段。
        official = official.http1_only();
        let client = Client::builder()
            .http1_only()
            .https_only(!cfg!(feature = "test-ghcr"))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(reqwest::Error::without_url)
            .context(proxy_error::Upstream2)?;
        OciClient::read_with_reqwest(
            &registry,
            &repo,
            credentials.clone(),
            ReqwestTransport::new(client),
            ctx.transport(),
        )
        .context(proxy_error::Oci2)?
    } else {
        reader(&registry, &repo, credentials.clone(), ctx.transport()).context(proxy_error::Oci2)?
    };

    #[cfg(unix)]
    let mut prepared = None;

    #[cfg(unix)]
    let mut live = if let Some(targets) = &args.build_targets {
        let (index, plan) = build::prepare(
            targets,
            &repo,
            oci.clone(),
            key,
            ctx,
            args.system,
            args.build_targets_sha256_file.as_deref(),
        )
        .await
        .attach()?;
        prepared = Some(plan);
        index
    } else {
        LiveIndex::open(oci.clone(), key, pinned)
            .await
            .context(proxy_error::Index2)?
    };

    #[cfg(not(unix))]
    let mut live = LiveIndex::open(oci.clone(), key, pinned).await?;

    if uploading {
        live.observe_downloads();
    }
    let cache_index = CacheIndex::new(live, upstream_caches, Duration::from_secs(baseline_ttl));

    let state = AppState {
        repo,
        index: cache_index,
        oci_client: oci,
        // 回退只能访问配置的上游，阻止它把查询继续转发到其他域名。
        http_client: official
            .build()
            .map_err(reqwest::Error::without_url)
            .context(proxy_error::Upstream2)?,
    };

    #[cfg(unix)]
    let builds = match (prepared, args.build_session, writer, args.receipt_ttl_hours) {
        (Some(plan), Some(dir), Some(write), Some(reuse_hours)) => Some(
            build::start(
                plan,
                write,
                &dir,
                &state,
                build::Issuance {
                    signing_key_stdin: args.signing_key_stdin,
                    signing_key_file: args.signing_key_file,
                    reuse_hours,
                },
                ctx,
            )
            .await
            .attach()?,
        ),
        _ => None,
    };

    let build_health = state.index.live.build_health.clone();
    let mut app = create_router(state);
    if let Some(health) = build_health {
        app = health.monitor_build(app);
    }
    if args.segments.is_some() {
        app = app.layer(Extension(Downloads::new(store)))
    }
    // 读取权限和完整快照核实之前，不能建立或覆盖本地会话。
    let session = index_dir
        .as_deref()
        .map(|dir| Session::open(dir, port).attach())
        .transpose()
        .context(proxy_error::SessionFile2)?;
    if let Some(session) = &session {
        let key = ctx.public_key().context(proxy_error::Cli2)?.to_owned();
        app = session.protect(ReadHealth::monitor(
            app,
            key,
            args.failure_directory.map(journal::Journal::start),
        ));
        if let Some(path) = args.ready_file {
            File::create_new(path).context(proxy_error::ReadyFile2)?;
        }
    }
    // 请求端口为零时，由系统在绑定时分配实际端口。
    if let Ok(listening) = listener.local_addr() {
        runtime_info!("缓存代理监听端口 {}", listening.port());
    }
    Ok(async move {
        let serve = async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
                .context(proxy_error::Server2)
        };
        if let Some(session) = session {
            tokio::select! {
                result=serve=>result,
                revoked=session.revoked()=> { revoked.attach()?; proxy_error::Revoked2.fail() },
            }
        } else {
            let result = serve.await.attach();
            #[cfg(unix)]
            if let Some(builds) = builds {
                builds.finish().await.attach()?;
            }
            result
        }
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::Args;
    use crate::cli::{Cli, Commands};

    /// `None` 表示测试中的参数组合未被解析器接受，断言只关心是否接受。
    fn personal(flags: &str) -> Option<Args> {
        #[expect(
            clippy::disallowed_methods,
            reason = "测试只断言整组参数是否被解析器接受"
        )]
        let cli = Cli::try_parse_from(
            [
                "nixcache",
                "proxy",
                "--repo",
                "owner/cache",
                "--personal",
                "--public-key",
                "fixture:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "--github-token-stored",
            ]
            .into_iter()
            .chain(flags.split_whitespace()),
        )
        .ok()?;
        let Commands::Proxy(args) = cli.command else {
            unreachable!()
        };
        Some(args)
    }

    #[test]
    fn directory_requires_explicit_storage_settings() {
        let flags = "--segments disk --partial-dir /data --disk-limit-mib 17 --partial-ttl-hours 8";
        let args = personal(flags).unwrap();
        let dir = args.directory().unwrap().unwrap();
        assert_eq!(dir.parent.to_str(), Some("/data"));
        assert_eq!(dir.limit_mib.get(), 17);
        assert_eq!(dir.ttl_hours.get(), 8);
        for option in [
            "--partial-dir /data",
            "--disk-limit-mib 17",
            "--partial-ttl-hours 8",
        ] {
            assert!(personal(&flags.replace(option, "")).is_none());
            let memory = personal(&format!("--segments memory {option}")).unwrap();
            assert!(memory.directory().is_err());
        }
        for value in ["0", "-1", "4294967296"] {
            assert!(personal(&flags.replace(" 17", &format!(" {value}"))).is_none());
            assert!(personal(&flags.replace(" 8", &format!(" {value}"))).is_none());
        }
        assert!(
            personal(&flags.replace("/data", "relative"))
                .unwrap()
                .directory()
                .is_err()
        );
        assert!(personal("").is_none());
        assert!(
            personal("--segments memory")
                .unwrap()
                .directory()
                .unwrap()
                .is_none()
        );
        assert!(Cli::try_parse_from(["nixcache", "proxy"]).is_err());
    }
}
