#[cfg(not(unix))]
use std::future;

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use axum::Extension;
use nixcache_ghcr::{OciClient, ReqwestTransport, create_tokio_reqwest_client};
use reqwest::{Client, redirect::Policy};
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::options::{
    AuthTokenArgs, CachePolicyArgs, DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT, OciTargetArgs,
    ServerBindArgs,
};

mod download;
mod error;
mod health;
mod index;
mod partial;
mod personal;
mod proxy;

use download::Downloads;
use error::ProxyError;
use index::{CacheIndex, CascadingProxyConfig};
pub use personal::{AuthArgs, CacheArgs, authenticate, clean};
use proxy::{AppState, create_router};

#[derive(clap::Args, Debug)]
pub struct Args {
    #[command(flatten)]
    oci: OciTargetArgs,

    #[command(flatten)]
    bind: ServerBindArgs,

    #[command(flatten)]
    auth: AuthTokenArgs,

    #[command(flatten)]
    cache: CachePolicyArgs,

    /// 仅监听本机，用系统凭据库访问 GHCR，生成独立的本地 netrc
    #[arg(long,conflicts_with_all=["github_token","index_dir"])]
    personal: bool,

    /// 项目独立固定的缓存签名公钥，个人代理在返回元数据前验签
    #[arg(long, requires = "personal", required_if_eq("personal", "true"))]
    trusted_key: Option<String>,

    /// 引导时通过匿名管道临时提供只读令牌
    #[arg(long, requires = "personal")]
    token_stdin: bool,

    /// 启用分段并指定残片保存方式。未指定时沿用普通传输
    #[arg(long, value_enum, requires = "personal")]
    segments: Option<Segments>,

    /// 磁盘模式的父目录，可指向内存盘
    #[arg(long, requires = "segments")]
    partial_dir: Option<PathBuf>,

    /// 所有未完成归档的磁盘配额，默认 5 GiB
    #[arg(long, default_value_t = 5120)]
    disk_limit_mib: u64,

    /// 闲置残片保留时间，默认一天
    #[arg(long, default_value_t = 24)]
    partial_ttl_hours: u64,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Segments {
    Memory,
    Disk,
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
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

    info!("Shutting down...");
}

pub async fn run(args: Args) -> Result<(), ProxyError> {
    let (repo, registry) = args.oci.resolve()?;
    let (listen, port) = args
        .bind
        .resolve(DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT);
    if args.personal && (listen != DEFAULT_SERVER_LISTEN || port == 0) {
        return Err(ProxyError::Personal(
            "个人代理仅允许监听 127.0.0.1 的指定端口",
        ));
    }
    let addr: SocketAddr = format!("{listen}:{port}").parse()?;
    let listener = TcpListener::bind(addr).await.map_err(ProxyError::Bind)?;
    let index_dir = if args.personal {
        personal::directory(&repo)?
    } else {
        args.cache.resolve_index_dir(&repo)
    };
    let session = args
        .personal
        .then(|| personal::Session::open(&index_dir, port))
        .transpose()
        .map_err(|_| ProxyError::Personal("创建本地认证文件失败"))?;
    let credentials = if args.personal {
        personal::read(&repo, args.token_stdin)?
    } else {
        args.auth.resolve_credentials().await
    };
    let store = if matches!(args.segments, Some(Segments::Disk)) {
        let limit = args.disk_limit_mib.saturating_mul(1024 * 1024);
        let ttl = Duration::from_secs(args.partial_ttl_hours.saturating_mul(3600));
        partial::Store::new(&index_dir, args.partial_dir.as_deref(), limit, ttl)
            .map_err(|_| warn!("分段目录不可用，仅在进程内重试"))
            .ok()
    } else {
        if args.partial_dir.is_some() {
            return Err(ProxyError::Personal(
                "--partial-dir 仅适用于 --segments disk",
            ));
        }
        None
    };
    let upstream_caches = args.cache.resolve_upstream_list();
    let index_ttl = args.cache.resolve_baseline_ttl();
    let baseline_tag = args.cache.resolve_baseline_tag();

    info!(
        "Starting nixcache-proxy for {}/{} on {}:{}",
        registry, repo, listen, port
    );
    info!(
        "Config: baseline_tag={}, index_ttl={}s",
        baseline_tag, index_ttl
    );
    info!("Index cache directory: {:?}", index_dir);
    info!("Upstream caches: {:?}", upstream_caches);

    let mut official = Client::builder().redirect(Policy::none());
    let oci = if args.segments.is_some() {
        // 分段使用独立的 HTTP/1.1 连接，避免 HTTP/2 单连接中断牵连所有分段。
        official = official.http1_only();
        let client = Client::builder()
            .http1_only()
            .https_only(true)
            .timeout(Duration::from_secs(120))
            .build()?;
        OciClient::with_transport(
            &registry,
            &repo,
            credentials.clone(),
            false,
            ReqwestTransport::new(client),
            Default::default(),
        )?
    } else {
        create_tokio_reqwest_client(
            &registry,
            &repo,
            credentials.clone(),
            false,
            Default::default(),
        )?
    };

    let proxy_config = CascadingProxyConfig {
        repo: repo.clone(),
        registry,
        baseline_tag,
        upstream_caches,
        baseline_ttl: Duration::from_secs(index_ttl),
        index_dir,
    };

    let cache_index = CacheIndex::with_config(proxy_config, credentials)?;

    let state = AppState {
        repo,
        index: cache_index,
        oci_client: oci,
        // 回退只能访问配置的上游，阻止它把查询继续转发到其他域名。
        http_client: official.build()?,
    };

    let mut app = create_router(state);
    if args.segments.is_some() {
        app = app.layer(Extension(Downloads::new(store)))
    }
    if let Some(session) = &session {
        let key = args
            .trusted_key
            .ok_or(ProxyError::Personal("个人代理需要 --trusted-key"))?;
        app = session.protect(health::ReadHealth::monitor(app, key))
    }
    info!("Listening on http://{}", addr);
    let serve = async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await
            .map_err(ProxyError::Server)
    };
    if let Some(session) = session {
        tokio::select! {
            result=serve=>result,
            _=session.revoked()=>Err(ProxyError::Personal("本地代理会话已撤销")),
        }
    } else {
        serve.await
    }
}
