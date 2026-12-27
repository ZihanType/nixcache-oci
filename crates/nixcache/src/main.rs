use std::{env, error::Error, process};

use clap::Parser;
use mimalloc::MiMalloc;
use nixcache::{
    artifact,
    capture::{CaptureOptions, run_capture},
    cli::{Cli, Commands},
    device,
    init::{check_private_package, initialize_cache},
    inventory::{self, probe},
    list::run_list,
    metadata::MetadataClient,
    metrics,
    options::{CliError, DEFAULT_BASELINE_TAG, OciTargetArgs},
    promote, publication,
    publish::{Publisher, check_round, save_evidence},
    report,
    retention::run_retained_gc,
    server,
    summary::write_package_deletion_summary,
    verification::verify,
};
use nixcache_ghcr::create_tokio_reqwest_client;
use serde_json::to_string_pretty;
use tracing_subscriber::fmt;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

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
        Commands::Metadata { .. }
            | Commands::Gc(_)
            | Commands::Publish { .. }
            | Commands::PublishStatus { .. }
            | Commands::PublishClose { .. }
            | Commands::List(_)
            | Commands::Probe { .. }
            | Commands::Proxy(_)
            | Commands::Auth(_)
            | Commands::Device(_)
    );
    if !metadata {
        fmt::init();
    }
    OciTargetArgs::validate_environment()?;
    if matches!(&cli.command, Commands::Promote(_) | Commands::List(_))
        && env::var_os("NIXCACHE_TARGET_TAG").is_some()
    {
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
        Commands::Device(args) => device::run(args)?,
        Commands::Auth(args) => server::authenticate(args).await?,
        Commands::Cache(args) => server::clean(args)?,
        Commands::Artifact(command) => artifact::run(command)?,
        Commands::Metadata { input_id_file } => {
            let index = MetadataClient::from_actions(&input_id_file)?
                .index()
                .await?;
            println!("{{\"entries\":{}}}", index.entries.len());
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

        Commands::Verify {
            receipt,
            from,
            to,
            probe_only,
        } => verify(&receipt, &from, &to, probe_only).await?,
        Commands::Proxy(args) => server::run(args).await?,
        #[cfg(unix)]
        Commands::BuildDrain { build_session } => server::drain(&build_session).await?,
        Commands::Init { oci, auth } => {
            let (repo, registry, credentials) = oci.authenticated(&auth).await?;
            initialize_cache(&registry, &repo, credentials).await?;
        }
        Commands::PublishClose { input_id_file } => {
            MetadataClient::from_actions(&input_id_file)?
                .close_round()
                .await?;
        }
        Commands::PublishStatus {
            input_id_file,
            diagnostics,
        } => {
            check_round(&input_id_file, diagnostics.as_deref()).await?;
        }
        Commands::Publish {
            input_id_file,
            path,
            official_evidence,
            signing,
        } => {
            let publisher = Publisher::from_actions(&input_id_file, &signing).await?;
            let state = publisher.publish(&path).await?;
            if let Some(published) = state.published {
                println!(
                    "{{\"retained_at\":{},\"retain_until\":{}}}",
                    published.retained_at, published.retain_until
                );
            } else if let Some(official) = state.official {
                if let Some(path) = official_evidence {
                    save_evidence(&path, &official)?;
                }
                println!("{{\"official\":true,\"pending\":{}}}", state.pending);
            } else {
                println!("{{\"pending\":true}}");
            }
        }
        Commands::Capture(args) => {
            let (repo, registry, credentials) = args.oci.authenticated(&args.auth).await?;
            let run_id = args.session.resolve_run_id().unwrap_or(0);
            let job_id = args.session.resolve_job_id("default-job");
            let system = args.session.resolve_system();
            let signing_key = args.signing.resolve_signing_key_str();
            let export_concurrency = args.resolve_export_concurrency();
            let capture_opts = CaptureOptions {
                build_json: args.build_json.as_deref(),
                probe: args.probe.as_deref(),
                repo: &repo,
                registry: &registry,
                run_id,
                job_id: &job_id,
                system_opt: system.as_deref(),
                signing_key_file: signing_key.as_deref(),
                credentials,
                output_receipt_path: args.output_receipt.as_deref(),
                export_concurrency,
                check_official_cache: args.check_official_cache,
                explicit_paths: &args.paths,
                capture_mode: args.capture_mode,
            };

            run_capture(&capture_opts).await?;
        }
        Commands::Publication {
            operation,
            input,
            target,
        } => {
            let (repo, registry, credentials) = target.oci.authenticated(&target.auth).await?;
            let oci = create_tokio_reqwest_client(
                &registry,
                &repo,
                credentials,
                operation.writes(),
                Default::default(),
            )?;
            publication::run(&oci, operation, &input, &target.output).await?;
        }
        Commands::Promote(args) => {
            let (repo, registry, credentials) = args.oci.authenticated(&args.auth).await?;
            promote::publish(
                &args.resolve_receipt_paths(),
                args.plan.as_deref(),
                &repo,
                &registry,
                DEFAULT_BASELINE_TAG,
                credentials,
            )
            .await?;
        }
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
