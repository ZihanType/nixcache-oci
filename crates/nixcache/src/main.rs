use std::{env, process};

use clap::{Error as ParseError, Parser, error::ErrorKind};
use error2::prelude::*;
use mimalloc::MiMalloc;
use nixcache::{
    BuilderError,
    artifact::{self, ArtifactError},
    cli::{Cli, Commands, Deletion},
    init::{self, check_scheduling, initialize_cache},
    inputs::in_actions,
    inventory::{self, probe},
    list::run_list,
    logging::{self, LogLevel},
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
use nixcache_core::{cli_result, diagnostic, public_warning};
use nixcache_ghcr::{OciError, create_tokio_reqwest_client};
use serde::Serialize;

#[derive(Serialize)]
struct Metadata {
    entries: usize,
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
enum AppError {
    #[error2(display("{source}"))]
    Build { source: BuilderError },
    #[error2(display("{source}"))]
    Proxy { source: ProxyError },
    #[error2(display("{source}"))]
    Cli { source: CliError },
    #[error2(display("{source}"))]
    Artifact { source: ArtifactError },
    #[error2(display("{source}"))]
    Oci { source: OciError },
    #[error2(display("{source}"))]
    Json {
        source: serde_json::Error,
        backtrace: Backtrace,
    },
    #[error2(display("无法核实发布计划、回执或生产快照，已停止发布"))]
    Publication { source: WorkflowError },
    #[error2(display("无法核实原验收快照、归档或 24 小时窗口，材料不可恢复时请重新构建"))]
    Snapshot { source: WorkflowError },
    #[error2(display("缺少 --repo"))]
    MissingRepo { backtrace: Backtrace },
    #[error2(display("当前无法确认调度已开放"))]
    Scheduling { source: BuilderError },
    #[error2(display("无法核实重建时间"))]
    RebuiltAt { source: BuilderError },
}

impl AppError {
    // 工作流只允许公开固定分类。第三方错误链和用户输入不能拼进日志。
    fn public_message(&self) -> &'static str {
        match self {
            Self::Publication { .. } => "无法核实发布计划、回执或生产快照，已停止发布",
            Self::Snapshot { .. } => "无法核实原验收快照、归档或 24 小时窗口，请重新构建",
            Self::Proxy { .. } => "GHCR 代理或凭据操作失败",
            Self::Build {
                source: BuilderError::Flake { .. },
                ..
            } => "无法解析指定的 Flake 属性",
            Self::Build {
                source: BuilderError::Inventory { .. },
                ..
            } => "GHCR 存储盘点失败，请核对加密报告",
            Self::Build {
                source: BuilderError::Metrics { .. },
                ..
            } => "上传计量失败，请核对计量报告",
            Self::Build { .. } => "GHCR 缓存操作失败",
            Self::Cli {
                source: CliError::RunMismatch { .. },
                ..
            } => "显式运行信息与当前作业不符",
            Self::Cli { .. } => "参数或凭据无效",
            Self::Artifact { .. } => "附件或凭据操作失败",
            Self::Oci { .. } => "GHCR 请求失败",
            Self::Json { .. } => "JSON 编码失败",
            Self::MissingRepo { .. } => "缺少 --repo",
            Self::Scheduling { .. } => "当前无法确认调度已开放",
            Self::RebuiltAt { .. } => "无法核实重建时间",
        }
    }
}
use nixcache::diagnostic;
use serde_json::to_string_pretty;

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
    if let Err(error) = run().await.attach() {
        diagnostic!("{}", diagnostic::render(&error));
        if in_actions() {
            public_warning!("{}", error.public_message());
        }
        // 临时代理按退出状态区别完整性故障和终端故障，均不得转入回源菜单。
        let code = match &error {
            AppError::Proxy {
                source: ProxyError::Prompt { .. },
                ..
            } => 74, // EX_IOERR
            AppError::Proxy { source, .. } if source.is_integrity_error() => 65, // EX_DATAERR
            _ => 1,
        };
        process::exit(code);
    }
}

fn parse_cli() -> Result<Cli, ParseError> {
    let args: Vec<_> = env::args_os().collect();
    // Clap 会把不同子命令层级的同名全局参数合并，只保留最内层的值。
    // 在合并前拒绝重复指定，避免后面的级别意外开启日志。分隔符后的文件名不参与判断。
    for name in [
        "--log-level",
        "--artifact-key-stored",
        "--artifact-key-file",
    ] {
        let mut flags = args
            .iter()
            .skip(1)
            .take_while(|arg| *arg != "--")
            .filter(|arg| {
                *arg == name
                    || arg
                        .as_encoded_bytes()
                        .strip_prefix(name.as_bytes())
                        .is_some_and(|rest| rest.starts_with(b"="))
            });
        if flags.nth(1).is_some() {
            return Err(ParseError::raw(
                ErrorKind::ArgumentConflict,
                format!("只能指定一次 {name}"),
            ));
        }
    }
    Cli::try_parse_from(args)
}

async fn run() -> Result<(), AppError> {
    let cli = parse_cli().unwrap_or_else(|error| {
        // clap 的详细诊断可能包含原始参数、路径和派生出的建议值。
        if in_actions() && error.use_stderr() {
            logging::install(None, false, LogLevel::Off);
            public_warning!("命令行参数无效");
            process::exit(error.exit_code());
        }
        error.exit()
    });
    #[cfg(feature = "test-ghcr")]
    fixtures::install(cli.fixtures);
    let ctx = &cli.inputs;
    logging::install(ctx.diagnostic_output.clone(), !in_actions(), ctx.log_level);
    ctx.validate().context(app_error::Cli2)?;
    match cli.command {
        Commands::Auth(args) => server::authenticate(args, ctx)
            .await
            .context(app_error::Proxy2)?,
        Commands::Cache(args) => server::clean(args).context(app_error::Proxy2)?,
        Commands::Artifact(command) => artifact::run(command, ctx)
            .await
            .context(app_error::Artifact2)?,
        Commands::Metadata {
            oci,
            auth,
            non_interactive,
        } => {
            let (repo, registry) = oci.resolve().context(app_error::Cli2)?;
            let index = server::list_index(&repo, &registry, non_interactive, &auth, ctx)
                .await
                .context(app_error::Build2)?;
            cli_result!(
                "{}",
                to_string_pretty(&Metadata {
                    entries: index.len()
                })
                .context(app_error::Json2)?
            );
        }
        Commands::Inventory {
            read,
            request_budget,
        } => inventory::run(read, request_budget, ctx)
            .await
            .context(app_error::Build2)?,
        Commands::Probe {
            read,
            system,
            suffix,
            max_bytes,
        } => probe(read, system, &suffix, max_bytes, ctx)
            .await
            .context(app_error::Build2)?,
        Commands::Report(args) => report::run(args).await.context(app_error::Build2)?,
        Commands::Metrics {
            repo,
            directory,
            expected,
            output,
        } => metrics::run(&directory, expected.as_deref(), &output, ctx, repo)
            .context(app_error::Build2)?,

        Commands::Proxy(args) => server::run(args, ctx).await.context(app_error::Proxy2)?,
        #[cfg(unix)]
        Commands::BuildDrain { build_session } => server::drain(&build_session)
            .await
            .context(app_error::Proxy2)?,
        Commands::CheckScheduling {
            oci,
            auth,
            rebuilt_at,
        } => {
            let (repo, registry, credentials) =
                oci.authenticated(&auth).context(app_error::Cli2)?;
            let oci =
                create_tokio_reqwest_client(&registry, &repo, credentials, false, ctx.transport())
                    .context(app_error::Oci2)?;
            check_scheduling(&oci)
                .await
                .context(app_error::Scheduling2)?;
            if rebuilt_at {
                let at = init::rebuilt_at(&oci)
                    .await
                    .context(app_error::RebuiltAt2)?;
                cli_result!("{}", to_string_pretty(&at).context(app_error::Json2)?);
            }
        }
        Commands::RebuildIndex { oci, auth } => rebuild::run(oci, auth, ctx)
            .await
            .context(app_error::Build2)?,
        Commands::Init { oci, auth } => {
            let (repo, registry, credentials) =
                oci.authenticated(&auth).context(app_error::Cli2)?;
            initialize_cache(&registry, &repo, credentials, ctx)
                .await
                .context(app_error::Build2)?;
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
            let (repo, registry, credentials) =
                oci.authenticated(&auth).context(app_error::Cli2)?;
            let oci =
                create_tokio_reqwest_client(&registry, &repo, credentials, true, ctx.transport())
                    .context(app_error::Oci2)?;
            fixture(
                &oci,
                &signing,
                ctx.public_key().context(app_error::Cli2)?,
                system,
                path,
                prepare_only,
            )
            .await
            .context(app_error::Build2)?;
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
            .await
            .context(app_error::Proxy2)?;
        }
        Commands::Publication(operation) => round::run(operation, ctx)
            .await
            .context(app_error::Publication2)?,
        Commands::Snapshot { repo, operation } => {
            snapshot::run(operation, ctx, repo.context(app_error::MissingRepo2)?)
                .await
                .context(app_error::Snapshot2)?
        }
        Commands::List(args) => {
            let (repo, registry) = args.oci.resolve().context(app_error::Cli2)?;

            run_list(&args, &repo, &registry, ctx)
                .await
                .context(app_error::Build2)?;
        }

        Commands::Gc(args) => run_retained_gc(&args, ctx)
            .await
            .context(app_error::Build2)?,
        Commands::DeletePackage {
            oci,
            auth,
            operation,
        } => {
            let (repo, registry) = oci.resolve().context(app_error::Cli2)?;
            let oci = create_tokio_reqwest_client(
                &registry,
                &repo,
                auth.resolve_credentials().context(app_error::Cli2)?,
                matches!(operation, Deletion::Confirm(_)),
                ctx.transport(),
            )
            .context(app_error::Oci2)?;
            match operation {
                Deletion::Preview => {
                    let preview = oci
                        .deletion()
                        .preview_package()
                        .await
                        .context(app_error::Oci2)?;
                    if env::var_os("GITHUB_ACTIONS").is_some() {
                        // 标签可能包含私有归档的摘要。工作流只能展示统计。
                        cli_result!("{preview}");
                    } else {
                        cli_result!("{}", to_string_pretty(&preview).context(app_error::Json2)?);
                    }
                    write_package_deletion_summary(Some(&preview)).await;
                }
                Deletion::Confirm(confirmation) => {
                    if oci
                        .deletion()
                        .delete_entire_package(&confirmation)
                        .await
                        .context(app_error::Oci2)?
                    {
                        write_package_deletion_summary(None).await;
                    } else {
                        cli_result!("缓存包为空，已跳过删除。");
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use nixcache::options::error::cli_error;

    use super::*;
    #[test]
    fn public_messages_exclude_input_and_error_context() {
        let error = cli_error::InvalidTime2 {
            flag: "--older-than",
            value: "private-input",
        }
        .build()
        .context(app_error::Cli2);
        assert!(error.to_string().contains("private-input"));
        assert!(!error.public_message().contains("private-input"));
    }
}
