use std::{env, process};

use clap::Parser;
use mimalloc::MiMalloc;
use nixcache::{
    BuilderError,
    artifact::{self, ArtifactError},
    cli::{Cli, Commands},
    init::{self, check_scheduling, initialize_cache},
    inventory::{self, probe},
    list::run_list,
    metrics,
    options::CliError,
    options::OciTargetArgs,
    rebuild, report,
    retention::run_retained_gc,
    round, server,
    server::ProxyError,
    snapshot,
    summary::write_package_deletion_summary,
    workflow::WorkflowError,
};
use nixcache_ghcr::{OciError, create_tokio_reqwest_client};
use serde::Serialize;
use thiserror::Error;

#[derive(Serialize)]
struct Metadata {
    entries: usize,
}

#[derive(Debug, Error)]
enum AppError {
    #[error(transparent)]
    Build(#[from] BuilderError),
    #[error(transparent)]
    Proxy(#[from] ProxyError),
    #[error(transparent)]
    Cli(#[from] CliError),
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error(transparent)]
    Oci(#[from] OciError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("无法核实发布计划、回执或生产快照，已停止发布")]
    Publication(#[source] WorkflowError),
    #[error("无法核实原验收快照、归档或 24 小时窗口，材料不可恢复时请重新构建")]
    Snapshot(#[source] WorkflowError),
    #[error("缺少 --repo")]
    MissingRepo,
    #[error("当前无法确认调度已开放")]
    Scheduling(#[source] BuilderError),
    #[error("无法核实重建时间")]
    RebuiltAt(#[source] BuilderError),
}
use serde_json::to_string_pretty;
use tracing_subscriber::fmt;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[cfg(feature = "test-ghcr")]
use nixcache::{fixtures, production::fixture};

fn main() {
    #[cfg(unix)]
    if server::notify_nix_build() {
        return;
    }
    run_cli();
}

#[tokio::main]
async fn run_cli() {
    if let Err(error) = run().await {
        eprintln!("{error}");
        let code = if matches!(&error,AppError::Proxy(e) if e.is_integrity_error()) {
            65
        } else {
            1
        };
        process::exit(code);
    }
}

async fn run() -> Result<(), AppError> {
    let cli = Cli::parse();
    #[cfg(feature = "test-ghcr")]
    fixtures::install(cli.fixtures);
    let ctx = &cli.inputs;
    ctx.validate()?;
    // 元数据请求的底层跟踪可能包含 URL、Store 路径和头部，公开 CI 只输出显式的汇总或错误类别。
    let metadata = matches!(
        cli.command,
        Commands::RebuildIndex { .. }
            | Commands::CheckScheduling { .. }
            | Commands::Metadata { .. }
            | Commands::Inventory { .. }
            | Commands::Gc(_)
            | Commands::Capture { .. }
            | Commands::Publication(_)
            | Commands::Snapshot { .. }
            | Commands::List(_)
            | Commands::Probe { .. }
            | Commands::Proxy(_)
            | Commands::Auth(_)
    );
    #[cfg(feature = "test-ghcr")]
    let metadata = metadata || matches!(cli.command, Commands::SnapshotFixture { .. });
    if !metadata {
        fmt::init();
    }
    match cli.command {
        Commands::Auth(args) => server::authenticate(args, ctx).await?,
        Commands::Cache(args) => server::clean(args)?,
        Commands::Artifact(command) => artifact::run(command, ctx).await?,
        Commands::Metadata {
            oci,
            auth,
            non_interactive,
        } => {
            let (repo, registry) = oci.resolve()?;
            let index = server::list_index(&repo, &registry, non_interactive, &auth, ctx).await?;
            println!(
                "{}",
                to_string_pretty(&Metadata {
                    entries: index.len()
                })?
            );
        }
        Commands::Inventory {
            read,
            request_budget,
        } => inventory::run(read, request_budget, ctx).await?,
        Commands::Probe {
            read,
            system,
            suffix,
            max_bytes,
        } => probe(read, system, &suffix, max_bytes, ctx).await?,
        Commands::Report(args) => report::run(args, ctx).await?,
        Commands::Metrics {
            repo,
            directory,
            expected,
            output,
        } => metrics::run(&directory, expected.as_deref(), &output, ctx, repo)?,

        Commands::Proxy(args) => server::run(args, ctx).await?,
        #[cfg(unix)]
        Commands::BuildDrain { build_session } => server::drain(&build_session).await?,
        Commands::CheckScheduling {
            oci,
            auth,
            rebuilt_at,
        } => {
            let (repo, registry, credentials) = oci.authenticated(&auth)?;
            let oci =
                create_tokio_reqwest_client(&registry, &repo, credentials, false, ctx.transport())?;
            check_scheduling(&oci).await.map_err(AppError::Scheduling)?;
            if rebuilt_at {
                let at = init::rebuilt_at(&oci).await.map_err(AppError::RebuiltAt)?;
                println!("{}", to_string_pretty(&at)?);
            }
        }
        Commands::RebuildIndex { oci, auth } => rebuild::run(oci, auth, ctx).await?,
        Commands::Init { oci, auth } => {
            let (repo, registry, credentials) = oci.authenticated(&auth)?;
            initialize_cache(&registry, &repo, credentials, ctx).await?;
        }
        #[cfg(feature = "test-ghcr")]
        Commands::SnapshotFixture {
            system,
            oci,
            auth,
            signing,
            path,
            prepare_only,
        } => {
            let (repo, registry, credentials) = oci.authenticated(&auth)?;
            let oci =
                create_tokio_reqwest_client(&registry, &repo, credentials, true, ctx.transport())?;
            fixture(
                &oci,
                &signing,
                ctx.public_key()?,
                system.as_deref(),
                path,
                prepare_only,
            )
            .await?;
        }
        #[cfg(unix)]
        Commands::Capture {
            system,
            repo,
            build_session,
            build_json,
            output_receipt,
        } => {
            server::capture(
                &build_session,
                &build_json,
                &output_receipt,
                system,
                &repo,
                ctx,
            )
            .await?;
        }
        Commands::Publication(operation) => round::run(operation, ctx)
            .await
            .map_err(AppError::Publication)?,
        Commands::Snapshot { repo, operation } => {
            snapshot::run(operation, ctx, repo.ok_or(AppError::MissingRepo)?)
                .await
                .map_err(AppError::Snapshot)?
        }
        Commands::List(args) => {
            let (repo, registry) = args.oci.resolve()?;

            if let Err(e) = run_list(&args, &repo, &registry, ctx).await {
                eprintln!("Cache list failed: {}", e);
                process::exit(1);
            }
        }

        Commands::Gc(args) => run_retained_gc(&args, ctx).await?,
        Commands::DeletePackage {
            repo,
            auth,
            confirm,
            dry_run,
        } => {
            let (repo, registry) = OciTargetArgs { repo: Some(repo) }.resolve()?;
            let oci = create_tokio_reqwest_client(
                &registry,
                &repo,
                auth.resolve_credentials()?,
                !dry_run,
                ctx.transport(),
            )?;
            if dry_run {
                let preview = oci.deletion().preview_package().await?;
                if env::var_os("GITHUB_ACTIONS").is_some() {
                    // 标签可能包含私有归档的摘要。工作流只能展示统计。
                    println!("{preview}");
                } else {
                    println!("{}", to_string_pretty(&preview)?);
                }
                write_package_deletion_summary(Some(&preview)).await;
            } else if let Some(confirmation) = confirm {
                if oci.deletion().delete_entire_package(&confirmation).await? {
                    write_package_deletion_summary(None).await;
                } else {
                    println!("缓存包为空，已跳过删除。");
                }
            }
        }
    }
    Ok(())
}
