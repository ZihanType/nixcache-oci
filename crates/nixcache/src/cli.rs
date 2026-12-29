use std::{num::NonZeroUsize, path::PathBuf};

use clap::{Parser, Subcommand, ValueEnum, value_parser};

use crate::{
    artifact::Artifact,
    inputs::Inputs,
    options::{AuthTokenArgs, ListArgs, OciTargetArgs, tool_version},
    report::ReportArgs,
    round::Publication,
    server,
    snapshot::Operation,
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
use crate::{fixtures::Fixtures, options::SigningKeyArgs};

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// 管理个人机器的 GHCR 只读凭据
    Auth(server::AuthArgs),
    /// 清理本机下载残片
    Cache(server::CacheArgs),
    /// 管理 CI 附件密钥与加密文件
    #[command(subcommand)]
    Artifact(Artifact),
    /// 核实 GHCR 生产索引和上传时间账本，仅显示条目数
    Metadata {
        #[command(flatten)]
        auth: AuthTokenArgs,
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
    },
    /// 在全局生产索引中选择一个无引用的小型探针
    Probe {
        #[command(flatten)]
        read: ReadArgs,
        #[arg(long)]
        system: String,
        #[arg(long)]
        suffix: String,
        #[arg(long)]
        max_bytes: u64,
    },
    /// 在本机查询历史统计并生成离线报告
    Report(ReportArgs),
    /// 汇总请求正文计量，保留重试和不完整请求
    Metrics {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        expected: Option<PathBuf>,
        #[arg(long)]
        output: PathBuf,
    },
    /// 启动本地读取代理，可通过 CI 专用构建会话启用后台上传
    Proxy(server::Args),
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
        #[arg(long)]
        system: Option<String>,
        #[command(flatten)]
        oci: OciTargetArgs,
        #[command(flatten)]
        auth: AuthTokenArgs,
        #[command(flatten)]
        signing: SigningKeyArgs,
        #[arg(long, required = true)]
        path: Vec<String>,
        #[arg(long)]
        prepare_only: bool,
    },
    /// 结束当前 CI 代理的通知并按内存中登记的目标补漏，成功后生成回执
    #[cfg(unix)]
    Capture {
        #[arg(long)]
        system: String,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        build_session: PathBuf,
        #[arg(long)]
        build_json: PathBuf,
        #[arg(long)]
        output_receipt: PathBuf,
    },
    /// 准备加密计划，按原字节提交一次，或只读恢复已提交的发布记录
    #[command(subcommand)]
    Publication(Publication),
    /// 冻结或只读验收一次真实构建
    Snapshot {
        #[arg(long, global = true)]
        repo: Option<String>,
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
        #[arg(long)]
        repo: String,
        #[command(flatten)]
        auth: AuthTokenArgs,
        #[arg(long, required_unless_present = "dry_run", conflicts_with = "dry_run")]
        confirm: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

/// JSON 供自动化读取；Action 使用 human 显示路径、归档大小和回收结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum GcReportFormat {
    #[default]
    Json,
    Human,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum GcMode {
    DryRun,
    Apply,
    CheckPermissions,
}

#[derive(Parser, Debug, Clone)]
pub struct GcArgs {
    /// 明确选择预览、实际回收或权限探测
    #[arg(long, value_enum)]
    pub mode: GcMode,
    #[arg(long, value_enum, default_value = "json")]
    pub report_format: GcReportFormat,

    /// 完整 GC 事件的 JSONL 审计文件，不受人类显示格式影响。
    #[arg(long)]
    pub report_file: Option<PathBuf>,

    /// 单次删除路径清单与历史快照的总数上限，为 GitHub REST 配额预留余量。
    #[arg(long, required_if_eq_any = [("mode", "apply"), ("mode", "dry-run")])]
    pub max_deletions: Option<NonZeroUsize>,

    #[command(flatten)]
    pub oci: OciTargetArgs,

    #[command(flatten)]
    pub auth: AuthTokenArgs,

    /// 已发布产物和未登记归档的保留天数。
    #[arg(
        long,
        required_if_eq_any = [("mode", "apply"), ("mode", "dry-run")],
        value_parser = value_parser!(u64).range(1..)
    )]
    pub retention_days: Option<u64>,

    /// 历史元数据快照自创建起的保留天数。
    #[arg(
        long,
        required_if_eq_any = [("mode", "apply"), ("mode", "dry-run")],
        value_parser = value_parser!(u64).range(1..)
    )]
    pub snapshot_retention_days: Option<u64>,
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
            "delete-package --repo team/cache --confirm preview-value",
        ] {
            Cli::try_parse_from(["nixcache"].into_iter().chain(args.split_whitespace())).unwrap();
        }
    }
}
