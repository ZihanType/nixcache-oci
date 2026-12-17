use std::{env, error::Error, process};

use clap::Parser;
use mimalloc::MiMalloc;
use nixcache::{
    capture::{CaptureOptions, run_capture},
    cli::{Cli, Commands},
    inventory::{self, probe},
    list::run_list,
    metrics,
    options::{CliError, DEFAULT_BASELINE_TAG, OciTargetArgs},
    retention::{check_existing_package, prepare_private, run_retained_gc, run_retained_promote},
    server,
    summary::write_package_deletion_summary,
    verification::verify,
};
use nixcache_ghcr::create_tokio_reqwest_client;
use tracing_subscriber::fmt;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("{error}");
        process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    fmt::init();

    let cli = Cli::parse();
    OciTargetArgs::validate_environment()?;
    if matches!(&cli.command, Commands::Promote(_)) && env::var_os("NIXCACHE_TARGET_TAG").is_some()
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
        Commands::Capture(args) => {
            let (repo, registry) = args.oci.resolve()?;
            let active_token = args.auth.resolve_token().await;
            let credentials = args.auth.credentials_from_token(active_token);
            if args.prepare_private {
                prepare_private(&registry, &repo, credentials).await?;
                return Ok(());
            }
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
        Commands::Promote(args) => {
            let (repo, registry) = args.oci.resolve()?;
            let credentials = args.auth.resolve_credentials().await;
            run_retained_promote(
                &args.resolve_receipt_paths(),
                &repo,
                &registry,
                DEFAULT_BASELINE_TAG,
                credentials,
            )
            .await?;
        }
        Commands::List(args) => {
            let (repo, registry) = args.oci.resolve()?;
            let credentials = args.auth.resolve_credentials().await;

            if let Err(e) = run_list(&args, &repo, &registry, credentials).await {
                eprintln!("Cache list failed: {}", e);
                process::exit(1);
            }
        }

        Commands::Gc(args) => {
            let (repo, registry) = args.oci.resolve()?;
            let credentials = args.auth.resolve_credentials().await;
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
                check_existing_package(&oci).await?;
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
                true,
                Default::default(),
            )?;
            if dry_run {
                let preview = oci.deletion().preview_package().await?;
                println!("ghcr.io/{repo}/nix-cache: {preview}");
                write_package_deletion_summary(Some(&preview)).await;
            } else if confirm {
                check_existing_package(&oci).await?;
                oci.deletion().delete_entire_package().await?;
                write_package_deletion_summary(None).await;
            }
        }
    }
    Ok(())
}
