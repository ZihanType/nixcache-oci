use std::{num::NonZeroUsize, path::PathBuf};

use clap::{Args, Error, Parser, Subcommand, error::ErrorKind};
use nixcache_core::{Repository, SystemArch};
use nixcache_ghcr::DeletionConfirmation;

mod gc;
pub use gc::GcArgs;
pub(crate) use gc::{DeletionLimit, GcDelivery, GcOperation, GcPolicy, GcReportFormat};

use crate::{
    artifact::Artifact,
    github::{Ci, Collect, DownloadInputs},
    inputs::Inputs,
    metrics::UploadReport,
    options::{
        AuthTokenArgs, ListArgs, OciTargetArgs, ReadTokenArgs, args::parsed_args, tool_version,
    },
    report::ReportCommand,
    round::Publication,
    sample::CaptureOutput,
    server,
    snapshot::Operation,
    stage::StageArgs,
};

#[derive(Parser, Debug)]
#[command(
    name = "nixcache",
    version = tool_version(env!("CARGO_PKG_VERSION")),
    about = "管理 GHCR 上的 Nix 二进制缓存"
)]
pub struct Cli {
    #[command(flatten)]
    pub inputs: Inputs,
    #[cfg(feature = "test-ghcr")]
    #[command(flatten)]
    pub fixtures: Fixtures,
    #[command(subcommand)]
    pub command: Commands,
}

#[cfg(feature = "test-ghcr")]
use nixcache_core::StorePath;

#[cfg(feature = "test-ghcr")]
use crate::{fixtures::Fixtures, options::SigningKeyArgs};

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// 从显式参数核实工作流材料、交付结果和只读升级验收
    #[command(subcommand)]
    Ci(Ci),
    /// 核实发布历史和原始附件，交付下一步操作及所需材料
    PublicationInputs(Collect),
    /// 下载并认证原构建输入，成功后才交付输入标识
    DownloadInputs(DownloadInputs),
    /// 只使用调度权限复核并派发已领取的作业，不读取附件或访问缓存
    RerunJobs {
        #[arg(long)]
        plans_file: PathBuf,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 通过常驻代理执行 -- 后的命令
    Exec(server::Exec),
    /// 启动独立的临时代理，核实生产索引后执行 -- 后的命令
    ExecTemporary(server::ExecTemporary),
    /// Home Manager 的原生 Nix 入口，只有构建类操作才使用代理
    GuardNix(server::GuardNix),
    /// 管理个人机器的 GHCR 只读凭据
    Auth(server::AuthArgs),
    /// 清理本机下载残片
    Cache(server::CacheArgs),
    /// 校验附件密钥文件，加密或解密 CI 附件
    #[command(subcommand)]
    Artifact(Artifact),
    /// 核实 GHCR 生产索引和上传时间账本，仅显示条目数
    Metadata {
        #[command(flatten)]
        auth: ReadTokenArgs,
        #[command(flatten)]
        oci: OciTargetArgs,
        /// 仅在可保证无交互时读取系统凭据
        #[arg(long)]
        non_interactive: bool,
    },
    /// 枚举 GHCR 可读版本并按内容摘要统计实际保存大小
    Inventory {
        #[command(flatten)]
        read: ReadArgs,
        /// 单次统计的 HTTP 请求上限，包含认证、分页、重试与重定向
        #[arg(long, default_value = "30000")]
        request_budget: NonZeroUsize,
        /// 工作流公开摘要文件，此时 --output 只交付加密报告
        #[arg(long, requires_all = ["artifact_key_file","run_repository","run_id","run_attempt"])]
        sealed_summary: Option<PathBuf>,
    },
    /// 在全局生产索引中选择一个无引用的小型探针
    Probe {
        #[command(flatten)]
        read: ReadArgs,
        #[arg(long,value_parser=SystemArch::parse_strict)]
        system: SystemArch,
        #[arg(long)]
        suffix: String,
        #[arg(long)]
        max_bytes: u64,
    },
    /// 在本机查询历史统计并生成离线报告
    #[command(subcommand)]
    Report(ReportCommand),
    /// 记录本次尝试的阶段计时和实际 GHCR 请求
    Stage(StageArgs),
    /// 核对工作流作业和各次尝试的上传计量附件，生成公开汇总
    UploadReport(UploadReport),
    /// 汇总请求正文计量，保留重试和不完整请求
    Metrics {
        #[arg(long)]
        repo: Option<Repository>,
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        expected: Option<PathBuf>,
        #[arg(long)]
        output: PathBuf,
    },
    /// 启动本地读取代理，可通过 CI 专用构建会话启用后台上传
    Proxy(server::Args),
    /// 管理当前作业的回环代理和构建通知
    ProxySession(server::ProxySession),
    /// 执行已经登记的 Nix 构建，按进程结果保存可验证报告与密封日志
    #[cfg(unix)]
    Build(server::Build),
    /// Nix 构建前钩子只检查当前调用的读取状态
    BeforeBuild(server::BeforeBuild),
    /// 从标准输入读取本次调用的代理状态或刷新响应
    ProxyStatus(server::Check),
    /// 结束本机构建通知并等待已接收的归档和元数据处理完毕，保留读取服务
    #[cfg(unix)]
    BuildDrain {
        #[arg(long)]
        build_session: PathBuf,
    },
    /// 确认 GHCR 私有且拒绝匿名拉取后创建空索引和账本，重复执行只校验
    Init {
        #[command(flatten)]
        oci: OciTargetArgs,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 在派发平台作业之前确认缓存未因索引重建而暂停
    CheckScheduling {
        /// 以 JSON 返回生产账本的最近重建时刻，从未重建时返回 null
        #[arg(long)]
        rebuilt_at: bool,
        #[command(flatten)]
        oci: OciTargetArgs,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 从全部不可变路径清单重建索引、从重建时续期并实际下载探针
    RebuildIndex {
        #[command(flatten)]
        oci: OciTargetArgs,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 仅用测试签名和本地路径驱动正式快照写入，不能连接生产 GHCR。
    #[cfg(feature = "test-ghcr")]
    SnapshotFixture {
        #[arg(long, value_parser=SystemArch::parse_strict)]
        system: Option<SystemArch>,
        #[command(flatten)]
        oci: OciTargetArgs,
        #[command(flatten)]
        auth: AuthTokenArgs,
        #[command(flatten)]
        signing: SigningKeyArgs,
        #[arg(long, required = true)]
        path: Vec<StorePath>,
        #[arg(long)]
        prepare_only: bool,
    },
    /// 结束当前 CI 代理的通知并按内存中登记的目标补漏，成功后生成回执
    #[cfg(unix)]
    Capture {
        #[arg(long,value_parser=SystemArch::parse_strict)]
        system: SystemArch,
        #[arg(long)]
        repo: Repository,
        #[arg(long)]
        build_session: PathBuf,
        #[arg(long)]
        build_json: PathBuf,
        #[command(flatten)]
        destination: CaptureOutput,
    },
    /// 准备加密计划，按原字节提交一次，或只读恢复已提交的发布记录
    #[command(subcommand)]
    Publication(Publication),
    /// 冻结或只读验收一次真实构建
    Snapshot {
        #[arg(long, global = true)]
        repo: Option<Repository>,
        #[command(subcommand)]
        operation: Operation,
    },
    /// 按条件查询缓存
    List(ListArgs),
    /// 按产物和历史元数据快照各自的保留期回收缓存
    ///
    /// 执行和预览都须提供两个保留天数及批次上限，权限探测只处理专用空版本。
    Gc(GcArgs),
    /// 销毁指定缓存包。用 --dry-run 核对目标及全部版本，再单独传入本次预览的 confirmation
    DeletePackage {
        #[command(flatten)]
        oci: OciTargetArgs,
        #[command(flatten)]
        auth: AuthTokenArgs,
        #[command(flatten)]
        operation: Deletion,
    },
}

#[derive(Debug)]
pub enum Deletion {
    Preview,
    Confirm(DeletionConfirmation),
}

#[derive(Args)]
struct DeletionFields {
    #[arg(long, required_unless_present = "dry_run", conflicts_with = "dry_run")]
    confirm: Option<DeletionConfirmation>,
    #[arg(long)]
    dry_run: bool,
}

parsed_args!(Deletion, DeletionFields);
impl TryFrom<DeletionFields> for Deletion {
    type Error = Error;

    fn try_from(raw: DeletionFields) -> Result<Self, Error> {
        match (raw.dry_run, raw.confirm) {
            (true, None) => Ok(Self::Preview),
            (false, Some(value)) => Ok(Self::Confirm(value)),
            (true, Some(_)) => Err(Error::raw(
                ErrorKind::ArgumentConflict,
                "预览不能同时确认删除",
            )),
            (false, None) => Err(Error::raw(
                ErrorKind::MissingRequiredArgument,
                "需要 --dry-run 或 --confirm",
            )),
        }
    }
}

#[derive(Parser, Debug, Clone)]
pub struct ReadArgs {
    #[command(flatten)]
    pub oci: OciTargetArgs,
    #[command(flatten)]
    pub auth: AuthTokenArgs,
    #[arg(long)]
    pub output: PathBuf,
}

#[cfg(test)]
mod tests {
    #[test]
    fn conflicting_inputs_and_empty_file_names_never_select_a_source() {
        for flags in [
            &["--github-token-stdin", "--github-token-stored"][..],
            &["--github-token-file", ""],
            &["--artifact-key-file", "key", "--artifact-key-stored"],
            &["--artifact-key-file", ""],
            &["--registry-username", "bad:name"],
            &["--patterns", " "],
        ] {
            assert!(
                Cli::try_parse_from(
                    ["nixcache", "list", "--repo", "team/repo"]
                        .into_iter()
                        .chain(flags.iter().copied())
                )
                .is_err(),
                "{flags:?}"
            );
        }
        assert!(
            Cli::try_parse_from([
                "nixcache",
                "proxy",
                "--repo",
                "team/repo",
                "--build-targets",
                "t",
                "--build-session",
                "s",
                "--signing-key-file",
                ""
            ])
            .is_err()
        );
    }

    use clap::CommandFactory;

    use super::*;

    #[test]
    fn inventory_request_budget_is_positive_and_defaults_to_the_original_limit() {
        let args = [
            "builder",
            "inventory",
            "--repo",
            "team/cache",
            "--output",
            "report.json",
        ];
        let Commands::Inventory { request_budget, .. } = Cli::try_parse_from(args).unwrap().command
        else {
            unreachable!()
        };
        assert_eq!(request_budget.get(), 30_000);
        assert!(Cli::try_parse_from(args.into_iter().chain(["--request-budget", "0"])).is_err());
    }

    #[test]
    fn only_ghcr_maintenance_commands_are_available() {
        let cli = Cli::command();
        for name in [
            "inventory",
            "gc",
            "rebuild-index",
            "publication",
            "snapshot",
        ] {
            assert!(cli.find_subcommand(name).is_some(), "{name}");
        }
        for name in ["backup", "recover", "device", "reuse-mode", "usage"] {
            assert!(cli.find_subcommand(name).is_none(), "{name}");
        }
    }

    #[test]
    fn stored_token_is_scoped_to_personal_reads() {
        fn check_help(command: &clap::Command) {
            let supported = matches!(command.get_name(), "proxy" | "list" | "metadata");
            assert_eq!(
                command
                    .get_arguments()
                    .any(|arg| arg.get_long() == Some("github-token-stored")),
                supported,
                "{}",
                command.get_name()
            );
            for child in command.get_subcommands() {
                check_help(child);
            }
        }
        check_help(&Cli::command());
        for command in [
            "proxy --personal --segments memory",
            "list --all",
            "metadata",
        ] {
            let args = ["nixcache"]
                .into_iter()
                .chain(command.split_whitespace())
                .chain(["--repo", "team/cache", "--github-token-stored"]);
            Cli::try_parse_from(args.clone()).unwrap();
            for other in [
                "--github-token-stdin",
                "--github-token-file token",
                "--registry-username user",
            ] {
                assert!(Cli::try_parse_from(args.clone().chain(other.split_whitespace())).is_err());
            }
        }
        for command in [
            "proxy",
            "report overview",
            "init",
            "gc --mode check-permissions",
        ] {
            let args = ["nixcache"]
                .into_iter()
                .chain(command.split_whitespace())
                .chain(["--repo", "team/cache", "--github-token-stored"]);
            assert!(Cli::try_parse_from(args).is_err(), "{command}");
        }
    }

    #[test]
    fn test_cli_clap_debug_assert() {
        Cli::command().debug_assert();
    }

    #[test]
    fn scopes_are_explicit_and_disjoint() {
        for args in [
            "capture",
            "capture --build-session s --build-json b --output-receipt r",
            "init --path p",
            "init --build-json b",
            "delete-package --repo team/cache",
            "delete-package --confirm",
            "delete-package --repo team/cache --confirm",
            "delete-package --repo team/cache --confirm preview-value",
            "gc",
            "gc --dry-run",
            "gc --retention-days 7",
            "gc --snapshot-retention-days 1 --dry-run",
            "gc --retention-days 0 --snapshot-retention-days 3",
            "gc --retention-days 7 --snapshot-retention-days 0",
            "gc --retention-days 3 --snapshot-retention-days invalid",
            "gc --repo team/cache --mode apply --retention-days 3 --snapshot-retention-days 7",
            "gc --repo team/cache --mode apply --max-deletions 3 --snapshot-retention-days 7",
            "gc --repo team/cache --mode dry-run --max-deletions 3 --retention-days 1",
            "gc --repo team/cache --mode apply --max-deletions 0 --retention-days 3 --snapshot-retention-days 7",
            "gc --repo team/cache --max-deletions 10 --retention-days 3 --snapshot-retention-days 7",
            "gc --check-permissions --dry-run",
        ] {
            assert!(
                Cli::try_parse_from(["nixcache"].into_iter().chain(args.split_whitespace()))
                    .is_err(),
                "{args}"
            );
        }
        for args in [
            "gc --mode check-permissions --repo team/cache",
            "gc --repo team/cache --mode dry-run --max-deletions 1 --retention-days 1 --snapshot-retention-days 7",
            "gc --repo team/cache --mode apply --max-deletions 10 --retention-days 7 --snapshot-retention-days 2",
            "init --repo owner/repo",
            "capture --repo team/cache --system x86_64-linux --build-session s --build-json b --output-receipt r",
            "delete-package --repo team/cache --dry-run",
            "delete-package --repo team/cache --confirm sha256:0000000000000000000000000000000000000000000000000000000000000000",
        ] {
            Cli::try_parse_from(["nixcache"].into_iter().chain(args.split_whitespace())).unwrap();
        }
    }
}
