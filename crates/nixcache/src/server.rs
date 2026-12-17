#[cfg(not(unix))]
use std::future;

use std::{net::SocketAddr, time::Duration};

use nixcache_ghcr::create_tokio_reqwest_client;
use reqwest::{Client, redirect::Policy};
use tokio::net::TcpListener;
use tracing::info;

use crate::options::{
    AuthTokenArgs, CachePolicyArgs, DEFAULT_SERVER_LISTEN, DEFAULT_SERVER_PORT, OciTargetArgs,
    ServerBindArgs,
};

mod error;
mod index;
mod proxy;

use error::ProxyError;
use index::{CacheIndex, CascadingProxyConfig};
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
    let credentials = args.auth.resolve_credentials().await;

    let index_dir = args.cache.resolve_index_dir(&repo);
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

    let oci = create_tokio_reqwest_client(
        &registry,
        &repo,
        credentials.clone(),
        false,
        Default::default(),
    )?;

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
        http_client: Client::builder().redirect(Policy::none()).build()?,
    };

    let app = create_router(state);

    let addr: SocketAddr = format!("{}:{}", listen, port).parse()?;
    let listener = TcpListener::bind(addr).await.map_err(ProxyError::Bind)?;
    info!("Listening on http://{}", addr);

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(ProxyError::Server)?;

    Ok(())
}
