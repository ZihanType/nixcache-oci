use std::{env, error::Error, process};

use clap::Parser;
use mimalloc::MiMalloc;
use nixcache::{
    artifact, backup,
    cli::{Cli, Commands},
    device,
    init::{check_private_package, initialize_cache},
    inventory::{self, probe},
    list::run_list,
    metadata::MetadataClient,
    metrics,
    options::{CliError, OciTargetArgs},
    publish::check_round,
    recovery, report,
    retention::run_retained_gc,
    reuse_mode, round, server, snapshot,
    summary::write_package_deletion_summary,
    usage,
};
use nixcache_ghcr::create_tokio_reqwest_client;
use serde_json::to_string_pretty;
use tracing_subscriber::fmt;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[cfg(feature = "test-ghcr")]
use nixcache::publish::{Publication, Publisher, save_evidence};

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
        Commands::Backup { .. }
            | Commands::Recover(_)
            | Commands::Metadata { .. }
            | Commands::Inventory { .. }
            | Commands::Usage(_)
            | Commands::Gc(_)
            | Commands::Capture { .. }
            | Commands::FinishRound { .. }
            | Commands::Snapshot(_)
            | Commands::PublishStatus { .. }
            | Commands::PublishClose { .. }
            | Commands::List(_)
            | Commands::Probe { .. }
            | Commands::Proxy(_)
            | Commands::Auth(_)
            | Commands::Device(_)
            | Commands::ReuseMode(_)
    );
    #[cfg(feature = "test-ghcr")]
    let metadata = metadata || matches!(cli.command, Commands::Publish { .. });
    if !metadata {
        fmt::init();
    }
    OciTargetArgs::validate_environment()?;
    if matches!(&cli.command, Commands::List(_)) && env::var_os("NIXCACHE_TARGET_TAG").is_some() {
        return Err(CliError::RemovedSetting("NIXCACHE_TARGET_TAG").into());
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
                return Err(CliError::RemovedSetting(key).into());
            }
        }
    }

    match cli.command {
        Commands::Backup {
            output,
            expect_empty,
        } => backup::run(&output, expect_empty).await?,
        Commands::Recover(args) => recovery::run(args).await?,
        Commands::Device(args) => device::run(args)?,
        Commands::ReuseMode(args) => reuse_mode::run(args)?,
        Commands::Auth(args) => server::authenticate(args).await?,
        Commands::Cache(args) => server::clean(args)?,
        Commands::Artifact(command) => artifact::run(command)?,
        Commands::Metadata { input_id_file } => {
            let index = MetadataClient::from_actions(&input_id_file)?
                .index()
                .await?;
            println!("{{\"entries\":{}}}", index.entries.len());
        }
        Commands::Usage(args) => usage::run(args).await?,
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
        Commands::Init { oci, auth } => {
            let (repo, registry, credentials) = oci.authenticated(&auth).await?;
            initialize_cache(&registry, &repo, credentials).await?;
        }
        Commands::PublishClose {
            input_id_file,
            cancel,
        } => {
            MetadataClient::from_actions(&input_id_file)?
                .close_round(cancel)
                .await?;
        }
        Commands::PublishStatus {
            input_id_file,
            diagnostics,
        } => {
            check_round(&input_id_file, diagnostics.as_deref()).await?;
        }
        #[cfg(feature = "test-ghcr")]
        Commands::Publish {
            input_id_file,
            path,
            official_evidence,
            signing,
        } => {
            let publisher = Publisher::from_actions(&input_id_file, &signing).await?;
            let state = publisher.publish(&path).await?;
            let pending = matches!(state, Publication::Pending(_));
            match state {
                Publication::Published(published) => println!(
                    "{{\"retained_at\":{},\"retain_until\":{}}}",
                    published.retained_at, published.retain_until
                ),
                Publication::Official(official) | Publication::Pending(Some(official)) => {
                    if let Some(path) = official_evidence {
                        save_evidence(&path, &official)?;
                    }
                    println!("{{\"official\":true,\"pending\":{pending}}}");
                }
                Publication::Pending(None) => println!("{{\"pending\":true}}"),
            }
        }
        #[cfg(unix)]
        Commands::Capture {
            build_session,
            build_json,
            output_receipt,
        } => {
            server::capture(&build_session, &build_json, &output_receipt).await?;
        }
        Commands::FinishRound {
            input_id_file,
            receipts_dir,
            diagnostics,
            target,
        } => {
            round::finish(
                &input_id_file,
                &receipts_dir,
                diagnostics.as_deref(),
                target,
            )
            .await?;
        }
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
                check_private_package(&oci).await?;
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
