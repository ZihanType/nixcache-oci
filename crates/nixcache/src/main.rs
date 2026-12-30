use error2::prelude::*;
use std::{env, process};

use clap::Parser;
use mimalloc::MiMalloc;
use nixcache::{
    BuilderError,
    artifact::{self, ArtifactError},
    cli::{Cli, Commands, Deletion},
    init::{self, check_scheduling, initialize_cache},
    inputs::in_actions,
    inventory::{self, probe},
    list::run_list,
    metrics,
    options::CliError,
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
impl AppError {
    // 工作流只允许公开固定分类。第三方错误链和用户输入不能拼进日志。
    fn public_message(&self) -> &'static str {
        match self {
            Self::Publication(_) => "无法核实发布计划、回执或生产快照，已停止发布",
            Self::Snapshot(_) => "无法核实原验收快照、归档或 24 小时窗口，请重新构建",
            Self::Build(BuilderError::Server(_)) | Self::Proxy(_) => "GHCR 代理或凭据操作失败",
            Self::Build(BuilderError::Flake(_)) => "无法解析指定的 Flake 属性",
            Self::Build(BuilderError::Inventory(_)) => "GHCR 存储盘点失败，请核对加密报告",
            Self::Build(BuilderError::Metrics(_)) => "上传计量失败，请核对计量报告",
            Self::Build(_) => "GHCR 缓存操作失败",
            Self::Cli(CliError::RunMismatch(_)) => "显式运行信息与当前作业不符",
            Self::Cli(_) => "参数或凭据无效",
            Self::Artifact(_) => "附件或凭据操作失败",
            Self::Oci(_) => "GHCR 请求失败",
            Self::Json(_) => "JSON 编码失败",
            Self::MissingRepo => "缺少 --repo",
            Self::Scheduling(_) => "当前无法确认调度已开放",
            Self::RebuiltAt(_) => "无法核实重建时间",
        }
    }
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
        if in_actions() {
            eprintln!("{}", error.public_message());
        } else {
            eprintln!("{error}");
        }
        let code = if matches!(&error, AppError::Proxy(e) if e.is_integrity_error()) {
            65
        } else {
            1
        };
        process::exit(code);
    }
}

async fn run() -> Result<(), AppError> {
    let cli = Cli::try_parse().unwrap_or_else(|error| {
        // clap 的详细诊断可能包含原始参数、路径和派生出的建议值。
        if in_actions() && error.use_stderr() {
            eprintln!("命令行参数无效");
            process::exit(error.exit_code());
        }
        error.exit()
    });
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
                create_tokio_reqwest_client(&registry, &repo, credentials, false, ctx.transport())
                    .attach()?;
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
                create_tokio_reqwest_client(&registry, &repo, credentials, true, ctx.transport())
                    .attach()?;
            fixture(
                &oci,
                &signing,
                ctx.public_key()?,
                system,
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

            run_list(&args, &repo, &registry, ctx).await?;
        }

        Commands::Gc(args) => run_retained_gc(&args, ctx).await?,
        Commands::DeletePackage {
            oci,
            auth,
            operation,
        } => {
            let (repo, registry) = oci.resolve()?;
            let oci = create_tokio_reqwest_client(
                &registry,
                &repo,
                auth.resolve_credentials()?,
                matches!(operation, Deletion::Confirm(_)),
                ctx.transport(),
            )
            .attach()?;
            match operation {
                Deletion::Preview => {
                    let preview = oci.deletion().preview_package().await.attach()?;
                    if env::var_os("GITHUB_ACTIONS").is_some() {
                        // 标签可能包含私有归档的摘要。工作流只能展示统计。
                        println!("{preview}");
                    } else {
                        println!("{}", to_string_pretty(&preview)?);
                    }
                    write_package_deletion_summary(Some(&preview)).await;
                }
                Deletion::Confirm(confirmation) => {
                    if oci
                        .deletion()
                        .delete_entire_package(&confirmation)
                        .await
                        .attach()?
                    {
                        write_package_deletion_summary(None).await;
                    } else {
                        println!("缓存包为空，已跳过删除。");
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_messages_exclude_input_and_error_context() {
        let error = AppError::Cli(CliError::InvalidTime {
            flag: "--older-than",
            value: "private-input".into(),
        });
        assert!(error.to_string().contains("private-input"));
        assert!(!error.public_message().contains("private-input"));
    }
}
