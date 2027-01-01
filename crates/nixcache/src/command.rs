use std::{env, marker::PhantomData, process};

use clap::{Error as ParseError, Parser, error::ErrorKind};
use error2::prelude::*;
use nixcache_core::{cli_result, diagnostic, public_warning};
use nixcache_ghcr::{
    OciError, reader,
    roles::{
        CheckPermissions, DeletePackage, Gc, Init, Publish, ReadOnly, Rebuild, Repair, Role, Upload,
    },
};
use serde::Serialize;
use tempfile::tempdir;

use crate::{
    BuilderError,
    artifact::{self, ArtifactError},
    cli::{Cli, Commands, Deletion},
    delegated, diagnostic, github,
    init::{self, check_scheduling, initialize_cache},
    inputs::{Inputs, in_actions},
    inventory::{self, probe},
    list::run_list,
    logging::{self, LogLevel},
    metrics,
    options::{AuthTokenArgs, CliError, OciTargetArgs},
    rebuild,
    registry::Access,
    report,
    retention::run_retained_gc,
    round, server,
    server::ProxyError,
    snapshot,
    summary::write_package_deletion_summary,
    workflow::WorkflowError,
};

#[derive(Serialize)]
struct Metadata {
    entries: usize,
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
enum AppError {
    #[error2(display("工作流操作失败，{source}"))]
    Ci { source: WorkflowError },
    #[error2(display("{source}"))]
    Build { source: BuilderError },
    #[error2(display("{source}"))]
    Proxy { source: ProxyError },
    #[error2(display("{source}"))]
    Control { source: server::ControlError },
    #[error2(display("{source}"))]
    Session { source: server::CiError },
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
    #[error2(display("报告未完成"))]
    Report { source: WorkflowError },
    #[error2(display("无法核实原验收快照、归档或复验有效期，材料不可恢复时请重新构建"))]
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
            Self::Ci { .. } => "工作流操作未完成，请核对输入和交付材料",
            Self::Report { .. } => "报告未完成，请检查运行身份和统计材料",
            Self::Publication { .. } => "无法核实发布计划、回执或生产快照，已停止发布",
            Self::Snapshot { .. } => "无法核实原验收快照、归档或复验有效期，请重新构建",
            Self::Session { source, .. } => source.public_message(),
            Self::Proxy { .. } | Self::Control { .. } => "GHCR 代理或凭据操作失败",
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

/// 只有命令分派器能选择作业角色。每次授权只用于建立一个连接。
#[must_use]
pub(crate) struct Ticket<R: Role>(PhantomData<R>);
fn read_only(
    target: &OciTargetArgs,
    auth: &AuthTokenArgs,
    ctx: &Inputs,
) -> Result<ReadOnly, AppError> {
    let (repo, registry, credentials) = target.authenticated(auth).context(app_error::Cli2)?;
    reader(&registry, &repo, credentials, ctx.transport()).context(app_error::Oci2)
}

fn writer<R: Role>(
    target: &OciTargetArgs,
    auth: &AuthTokenArgs,
    ctx: &Inputs,
) -> Result<Access<R>, AppError> {
    let (repo, registry, credentials) = target.authenticated(auth).context(app_error::Cli2)?;
    Access::open(ticket(), &registry, &repo, credentials, ctx.transport()).context(app_error::Oci2)
}

fn ticket<R: Role>() -> Ticket<R> {
    Ticket(PhantomData)
}

#[cfg(test)]
pub(crate) fn test_upload() -> Ticket<Upload> {
    ticket()
}
use serde_json::to_string_pretty;

#[cfg(feature = "test-ghcr")]
use crate::{fixtures, production::fixture};

pub fn main() {
    #[cfg(unix)]
    if server::notify_nix_build() {
        return;
    }
    run_cli();
}

#[tokio::main]
async fn run_cli() {
    if let Err(error) = run().await.attach() {
        if in_actions() {
            public_warning!("{}", error.public_message());
        }
        match &error {
            AppError::Proxy { source, .. } => {
                if let Some(status) = source.build_exit() {
                    delegated::terminate(status);
                }
            }
            AppError::Session {
                source: server::CiError::Command { status, .. },
                ..
            }
            | AppError::Control {
                source: server::ControlError::Command { status, .. },
                ..
            } => {
                delegated::terminate(*status);
            }
            _ => {}
        }
        process::exit(1);
    }
}

fn parse_cli() -> Result<Cli, ParseError> {
    let args: Vec<_> = env::args_os().collect();
    // Clap 会把不同子命令层级的同名全局参数合并，只保留最内层的值。
    // 在合并前拒绝重复指定，避免后面的级别意外开启日志。分隔符后的文件名不参与判断。
    for name in [
        "--log-level",
        "--artifact-key-file",
        "--warning-output",
        "--diagnostic-output",
        "--sealed-diagnostic-output",
        "--diagnostic-key-file",
        "--diagnostic-repo",
        "--diagnostic-log",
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
        if !error.use_stderr() {
            error.exit()
        }
        if in_actions() {
            logging::install(None, None, false, LogLevel::Off);
            public_warning!("命令行参数无效");
        } else if error.print().is_err() {
            logging::install(None, None, true, LogLevel::Off);
            public_warning!("命令行参数无效，无法显示详细帮助");
        }
        process::exit(1)
    });
    #[cfg(feature = "test-ghcr")]
    fixtures::install(cli.fixtures);
    let ctx = &cli.inputs;
    let scratch = ctx
        .sealed_diagnostic_output
        .as_ref()
        .map(|_| tempdir())
        .transpose();
    let trace = scratch
        .as_ref()
        .map_or(None, |dir| dir.as_ref().map(|dir| dir.path().join("trace")));
    logging::install(
        trace.clone().or_else(|| ctx.diagnostic_output.clone()),
        ctx.warning_output.clone(),
        !in_actions(),
        ctx.log_level,
    );
    if let Err(error) = &scratch {
        public_warning!(
            "::warning::无法创建附带诊断目录，系统错误类别为 {:?}",
            error.kind()
        );
    }
    let sources = artifact::Sources::for_command(&cli.command, ctx);
    let result = execute(cli.command, ctx).await.attach();
    if let Err(error) = &result {
        diagnostic!("{}", diagnostic::render(error));
    }
    if let (Some(path), Some(output)) = (trace, ctx.sealed_diagnostic_output.as_ref()) {
        let delivery = match sources {
            Some(sources) => sources.finish(ctx, path, result.is_err()).attach(),
            None => artifact::deliver_trace(ctx, &path, output).attach(),
        };
        if let Err(error) = delivery {
            public_warning!("::warning::无法加密附带诊断。");
            diagnostic!("附带诊断交付失败，{}", diagnostic::render(&error));
        }
    }
    result
}

async fn execute(command: Commands, ctx: &Inputs) -> Result<(), AppError> {
    ctx.validate().context(app_error::Cli2)?;
    match command {
        Commands::Ci(args) => args.run(ctx).context(app_error::Ci2)?,
        Commands::Exec(args) => args.run(ctx).await.context(app_error::Control2)?,
        Commands::ExecTemporary(args) => args.run(ctx).await.context(app_error::Control2)?,
        Commands::GuardNix(args) => args.run(ctx).await.context(app_error::Control2)?,
        Commands::Auth(args) => server::authenticate(args, ctx)
            .await
            .context(app_error::Proxy2)?,
        Commands::Cache(args) => server::clean(args).context(app_error::Proxy2)?,
        Commands::Artifact(command) => artifact::run(command, ctx).context(app_error::Artifact2)?,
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
            sealed_summary,
        } => inventory::run(read, request_budget, ctx, sealed_summary.as_deref())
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
        Commands::Report(args) => report::dispatch(args, ctx)
            .await
            .context(app_error::Report2)?,
        Commands::Stage(args) => args.run(ctx).context(app_error::Build2)?,
        Commands::UploadReport(args) => {
            let token = args.auth.resolve_token().context(app_error::Cli2)?;
            args.run(ctx, &token).context(app_error::Build2)?;
        }
        Commands::Metrics {
            repo,
            directory,
            expected,
            output,
        } => metrics::run(&directory, expected.as_deref(), &output, ctx, repo)
            .context(app_error::Build2)?,

        Commands::BeforeBuild(args) => args.run().await.context(app_error::Control2)?,
        Commands::ProxyStatus(args) => args.run().context(app_error::Proxy2)?,
        Commands::ProxySession(args) => args.run(ctx).await.context(app_error::Session2)?,
        Commands::Proxy(args) => {
            #[cfg(unix)]
            let upload = args.build_targets.as_ref().map(|_| ticket::<Upload>());
            #[cfg(not(unix))]
            let upload = None;
            server::run(args, ctx, upload)
                .await
                .context(app_error::Proxy2)?;
        }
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
                reader(&registry, &repo, credentials, ctx.transport()).context(app_error::Oci2)?;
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
        Commands::RebuildIndex { oci, auth } => {
            let writer = writer::<Rebuild>(&oci, &auth, ctx).attach()?;
            rebuild::run(writer, ctx).await.context(app_error::Build2)?;
        }
        Commands::Init { oci, auth } => {
            let writer = writer::<Init>(&oci, &auth, ctx).attach()?;
            initialize_cache(writer, ctx)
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
            let oci = Access::open(
                ticket::<Publish>(),
                &registry,
                &repo,
                credentials.clone(),
                ctx.transport(),
            )
            .context(app_error::Oci2)?;
            let uploader = Access::open(
                ticket::<Upload>(),
                &registry,
                &repo,
                credentials,
                ctx.transport(),
            )
            .context(app_error::Oci2)?;
            fixture(
                &oci,
                &uploader,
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
        Commands::Build(args) => args.run(ctx).await.context(app_error::Proxy2)?,
        #[cfg(unix)]
        Commands::Capture {
            system,
            repo,
            build_session,
            build_json,
            destination,
        } => {
            server::capture(
                &build_session,
                &build_json,
                &destination,
                system,
                &repo,
                ctx,
            )
            .await
            .context(app_error::Proxy2)?;
        }
        Commands::Publication(operation) => {
            use crate::round::{Job, Publication};
            let (job, round, output) = match operation {
                Publication::Prepare {
                    target,
                    receipts_dir,
                    round,
                    level,
                    snapshot_ttl_hours,
                } => {
                    let oci = writer::<Publish>(&target.oci, &target.auth, ctx).attach()?;
                    (
                        Job::Prepare {
                            oci,
                            receipts_dir,
                            level,
                            snapshot_ttl_hours,
                        },
                        round,
                        target.output,
                    )
                }
                Publication::Commit {
                    target,
                    input,
                    round,
                } => {
                    let oci = writer::<Publish>(&target.oci, &target.auth, ctx).attach()?;
                    (Job::Commit { oci, input }, round, target.output)
                }
                Publication::Recover {
                    target,
                    input,
                    round,
                } => {
                    let oci = read_only(&target.oci, &target.auth, ctx).attach()?;
                    (Job::Recover { oci, input }, round, target.output)
                }
            };
            round::run(job, ctx, round, &output)
                .await
                .context(app_error::Publication2)?;
        }
        Commands::DownloadInputs(args) => args.run(ctx).context(app_error::Publication2)?,
        Commands::PublicationInputs(args) => args.run(ctx).context(app_error::Publication2)?,
        Commands::RerunJobs { plans_file, auth } => {
            let token = auth.resolve_token().context(app_error::Cli2)?;
            github::dispatch(ctx, &plans_file, &token).context(app_error::Snapshot2)?;
        }
        Commands::Snapshot { repo, operation } => {
            use crate::snapshot::{Job, Operation};
            let repo = repo.context(app_error::MissingRepo2)?;
            let target = OciTargetArgs::from_target(Some(&repo)).context(app_error::Cli2)?;
            let job = match operation {
                Operation::Repair {
                    auth,
                    input,
                    diagnostics,
                    source_run,
                    source_attempt,
                    claim_retry,
                } => {
                    let oci = writer::<Repair>(&target, &auth, ctx).attach()?;
                    Job::Repair {
                        oci,
                        input,
                        diagnostics,
                        source_run,
                        source_attempt,
                        claim_retry,
                    }
                }
                Operation::RepairRecovered { auth } => {
                    Job::RepairRecovered(writer::<Repair>(&target, &auth, ctx).attach()?)
                }
                Operation::ClaimRetries {
                    auth,
                    candidates,
                    result_file,
                } => {
                    let token = auth.resolve_token().context(app_error::Cli2)?;
                    let credentials = auth.credentials(&token).context(app_error::Cli2)?;
                    let (repo, registry) = target.resolve().context(app_error::Cli2)?;
                    let oci = Access::open(
                        ticket::<Repair>(),
                        &registry,
                        &repo,
                        credentials,
                        ctx.transport(),
                    )
                    .context(app_error::Oci2)?;
                    Job::ClaimRetries {
                        oci,
                        token,
                        candidates,
                        result_file,
                    }
                }
                Operation::Retries { auth } => {
                    Job::Retries(read_only(&target, &auth, ctx).attach()?)
                }
                Operation::Verify {
                    auth,
                    input,
                    round,
                    diagnostics,
                    summary,
                    repair_directory,
                } => {
                    let oci = read_only(&target, &auth, ctx).attach()?;
                    Job::Verify {
                        oci,
                        input,
                        round,
                        diagnostics,
                        summary,
                        repair_directory,
                    }
                }
                Operation::Download {
                    auth,
                    round,
                    output_directory,
                } => Job::Download {
                    round,
                    output_directory,
                    token: auth.resolve_token().context(app_error::Cli2)?,
                },
                Operation::Restore {
                    input,
                    round,
                    output,
                } => Job::Restore {
                    input,
                    round,
                    output,
                },
            };
            snapshot::run(job, ctx, repo)
                .await
                .context(app_error::Snapshot2)?
        }
        Commands::List(args) => {
            let (repo, registry) = args.oci.resolve().context(app_error::Cli2)?;

            run_list(&args, &repo, &registry, ctx)
                .await
                .context(app_error::Build2)?;
        }

        Commands::Gc(args) => {
            use crate::{cli::GcOperation, retention::Mode};
            let mode = match &args.operation {
                GcOperation::DryRun(policy) => {
                    Mode::Preview(policy, read_only(&args.oci, &args.auth, ctx).attach()?)
                }
                GcOperation::Apply(policy) => {
                    Mode::Apply(policy, writer::<Gc>(&args.oci, &args.auth, ctx).attach()?)
                }
                GcOperation::CheckPermissions => {
                    Mode::Probe(writer::<CheckPermissions>(&args.oci, &args.auth, ctx).attach()?)
                }
            };
            run_retained_gc(ctx, mode)
                .await
                .context(app_error::Build2)?;
        }
        Commands::DeletePackage {
            oci,
            auth,
            operation,
        } => {
            let (repo, registry) = oci.resolve().context(app_error::Cli2)?;
            let credentials = auth.resolve_credentials().context(app_error::Cli2)?;
            match operation {
                Deletion::Preview => {
                    let oci = reader(&registry, &repo, credentials, ctx.transport())
                        .context(app_error::Oci2)?;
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
                    let oci = Access::open(
                        ticket::<DeletePackage>(),
                        &registry,
                        &repo,
                        credentials,
                        ctx.transport(),
                    )
                    .context(app_error::Oci2)?;
                    if oci
                        .delete_package(confirmation)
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
    use super::*;
    use crate::options::error::cli_error;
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
