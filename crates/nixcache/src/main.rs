use std::{env, error::Error, process};

use clap::Parser;
use mimalloc::MiMalloc;
use nixcache::{
    artifact,
    cli::{Cli, Commands},
    init::{self, check_scheduling, initialize_cache},
    inventory::{self, probe},
    list::run_list,
    metrics,
    options::{CliError, OciTargetArgs},
    rebuild, report,
    retention::run_retained_gc,
    round, server, snapshot,
    summary::write_package_deletion_summary,
};
use nixcache_ghcr::create_tokio_reqwest_client;
use serde_json::to_string_pretty;
use tracing_subscriber::fmt;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[cfg(feature = "test-ghcr")]
use nixcache::production::fixture;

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
        let code = if server::is_integrity_error(error.as_ref()) {
            65
        } else {
            1
        };
        process::exit(code);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let cli = Cli::parse();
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
            | Commands::Snapshot(_)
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
    OciTargetArgs::validate_environment()?;
    if matches!(&cli.command, Commands::List(_)) && env::var_os("NIXCACHE_TARGET_TAG").is_some() {
        return Err(CliError::UnsupportedSetting("NIXCACHE_TARGET_TAG").into());
    }
    if matches!(
        &cli.command,
        Commands::Gc(_) | Commands::DeletePackage { .. }
    ) {
        for key in [
            "NIXCACHE_DELETE_BLOBS",
            "NIXCACHE_STRICT",
            "NIXCACHE_PURGE_ALL",
            "NIXCACHE_FILTER_ALL",
            "NIXCACHE_GC_POLICY",
        ] {
            if env::var_os(key).is_some() {
                return Err(CliError::UnsupportedSetting(key).into());
            }
        }
    }

    match cli.command {
        Commands::Auth(args) => server::authenticate(args).await?,
        Commands::Cache(args) => server::clean(args)?,
        Commands::Artifact(command) => artifact::run(command)?,
        Commands::Metadata {
            oci,
            non_interactive,
        } => {
            let (repo, registry) = oci.resolve()?;
            let index = server::list_index(&repo, &registry, non_interactive).await?;
            println!("{{\"entries\":{}}}", index.len());
        }
        Commands::Inventory {
            read,
            request_budget,
        } => inventory::run(read, request_budget).await?,
        Commands::Probe {
            read,
            system,
            suffix,
            max_bytes,
        } => probe(read, &system, &suffix, max_bytes).await?,
        Commands::Report(args) => report::run(args).await?,
        Commands::Metrics {
            directory,
            expected,
            output,
        } => metrics::run(&directory, expected.as_deref(), &output)?,

        Commands::Proxy(args) => server::run(args).await?,
        #[cfg(unix)]
        Commands::BuildDrain { build_session } => server::drain(&build_session).await?,
        Commands::CheckScheduling {
            oci,
            auth,
            rebuilt_at,
        } => {
            let (repo, registry, credentials) = oci.authenticated(&auth).await?;
            let oci = create_tokio_reqwest_client(
                &registry,
                &repo,
                credentials,
                false,
                Default::default(),
            )?;
            check_scheduling(&oci)
                .await
                .map_err(|_| "当前无法确认调度已开放")?;
            if rebuilt_at {
                let at = init::rebuilt_at(&oci)
                    .await
                    .map_err(|_| "无法核实重建时间")?;
                println!("{}", to_string_pretty(&at)?);
            }
        }
        Commands::RebuildIndex { oci, auth } => rebuild::run(oci, auth).await?,
        Commands::Init { oci, auth } => {
            let (repo, registry, credentials) = oci.authenticated(&auth).await?;
            initialize_cache(&registry, &repo, credentials).await?;
        }
        #[cfg(feature = "test-ghcr")]
        Commands::SnapshotFixture {
            oci,
            auth,
            signing,
            path,
            prepare_only,
        } => {
            let (repo, registry, credentials) = oci.authenticated(&auth).await?;
            let oci = create_tokio_reqwest_client(
                &registry,
                &repo,
                credentials,
                true,
                Default::default(),
            )?;
            fixture(&oci, &signing, path, prepare_only).await?;
        }
        #[cfg(unix)]
        Commands::Capture {
            build_session,
            build_json,
            output_receipt,
        } => {
            server::capture(&build_session, &build_json, &output_receipt).await?;
        }
        Commands::Publication(operation) => round::run(operation).await?,
        Commands::Snapshot(operation) => snapshot::run(operation).await?,
        Commands::List(args) => {
            let (repo, registry) = args.oci.resolve()?;

            if let Err(e) = run_list(&args, &repo, &registry).await {
                eprintln!("Cache list failed: {}", e);
                process::exit(1);
            }
        }

        Commands::Gc(args) => {
            let (repo, registry, credentials) = args.oci.authenticated(&args.auth).await?;
            if args.check_permissions {
                if args.dry_run {
                    return Err("--check-permissions conflicts with --dry-run".into());
                }
                let oci = create_tokio_reqwest_client(
                    &registry,
                    &repo,
                    credentials,
                    true,
                    Default::default(),
                )?;
                check_scheduling(&oci).await?;
                oci.retention().check_delete_permission().await?;
            } else {
                run_retained_gc(&args, &repo, &registry, credentials).await?;
            }
        }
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
                auth.resolve_credentials().await,
                !dry_run,
                Default::default(),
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
