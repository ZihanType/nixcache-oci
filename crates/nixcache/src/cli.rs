use std::{num::NonZeroUsize, path::PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use nixcache_core::gc::RETENTION_DAYS;

use crate::{
    artifact::Artifact,
    device::Device,
    options::{AuthTokenArgs, ListArgs, OciTargetArgs, tool_version},
    recovery::Recover,
    report::ReportArgs,
    reuse_mode::ReuseMode,
    server,
    snapshot::Operation,
    usage::UsageArgs,
};

#[derive(Parser, Debug)]
#[command(
    name = "nixcache",
    version = tool_version(env!("CARGO_PKG_VERSION")),
    about = "管理 GHCR 上的 Nix 二进制缓存"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[cfg(feature = "test-ghcr")]
use crate::options::SigningKeyArgs;

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// 使用维护工作流的短期身份备份生产元数据，输出独立加密附件
    Backup {
        #[arg(long)]
        output: PathBuf,
        /// 首次部署必须读到空库，发现已有条目则拒绝生成附件
        #[arg(long)]
        expect_empty: bool,
    },
    /// 管理员在本机隔离读写，恢复缓存并验收
    Recover(Recover),
    /// 管理员通过本机 cf 登记、列出或撤销设备
    Device(Device),
    /// 管理员通过本机 cf 查询或切换复用登记模式
    ReuseMode(ReuseMode),
    /// 管理个人机器的两项只读凭据
    Auth(server::AuthArgs),
    /// 清理本机下载残片
    Cache(server::CacheArgs),
    /// 管理 CI 附件密钥与加密文件
    #[command(subcommand)]
    Artifact(Artifact),
    /// 使用当前 Actions 作业的短期身份读取生产索引，只显示条目数
    Metadata {
        #[arg(long, env = "NIXCACHE_INPUT_ID_FILE", hide_env_values = true)]
        input_id_file: PathBuf,
    },
    /// 只读查询 Cloudflare 账户与项目的免费额度消耗
    Usage(UsageArgs),
    /// 枚举 GHCR 可读版本并按内容摘要统计实际保存大小
    Inventory {
        #[command(flatten)]
        read: ReadArgs,
        /// 单次统计的 HTTP 请求上限，沿用原预算，包含认证、分页、重试与重定向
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
        #[arg(long, env = "NIXCACHE_BUILD_SESSION", hide_env_values = true)]
        build_session: PathBuf,
    },
    /// 首次建立空标记，核实 GHCR 包为私有且拒绝匿名拉取，重复执行只校验
    Init {
        #[command(flatten)]
        oci: OciTargetArgs,
        #[command(flatten)]
        auth: AuthTokenArgs,
    },
    /// 全部作业结束或整轮取消后关闭本轮发布授权，保留已发布内容
    PublishClose {
        /// 取消整轮，拒绝迟到的统一续期请求
        #[arg(long)]
        cancel: bool,
        #[arg(long, env = "NIXCACHE_INPUT_ID_FILE", hide_env_values = true)]
        input_id_file: PathBuf,
    },
    /// 核对本轮发布冲突，遇到冲突时以非零状态退出
    PublishStatus {
        #[arg(long, env = "NIXCACHE_INPUT_ID_FILE", hide_env_values = true)]
        input_id_file: PathBuf,
        /// 将私有诊断样本写入新文件，禁止公开输出
        #[arg(long)]
        diagnostics: Option<PathBuf>,
    },
    /// 仅供回环 GHCR 夹具验证单项发布协议
    #[cfg(feature = "test-ghcr")]
    Publish {
        #[arg(long, env = "NIXCACHE_INPUT_ID_FILE", hide_env_values = true)]
        input_id_file: PathBuf,
        #[arg(long)]
        path: String,
        /// 使用官方替代路径时，将已验证的证据保存到新建的私有文件
        #[arg(long)]
        official_evidence: Option<PathBuf>,
        #[command(flatten)]
        signing: SigningKeyArgs,
    },
    /// 结束当前 CI 代理的通知并按内存中登记的目标补漏，成功后生成回执
    #[cfg(unix)]
    Capture {
        #[arg(long, env = "NIXCACHE_BUILD_SESSION", hide_env_values = true)]
        build_session: PathBuf,
        #[arg(long)]
        build_json: PathBuf,
        #[arg(long, env = "NIXCACHE_OUTPUT_RECEIPT", hide_env_values = true)]
        output_receipt: PathBuf,
    },
    /// 关闭整轮发布授权，核对各平台回执，统一续期后保存可供验收的材料
    FinishRound {
        #[arg(long, env = "NIXCACHE_INPUT_ID_FILE", hide_env_values = true)]
        input_id_file: PathBuf,
        #[arg(long)]
        receipts_dir: PathBuf,
        #[arg(long)]
        diagnostics: Option<PathBuf>,
        #[command(flatten)]
        target: ReadArgs,
    },
    /// 冻结或只读验收一次真实构建
    #[command(subcommand)]
    Snapshot(Operation),
    /// 按条件查询缓存
    List(ListArgs),
    /// 根据最近一次成功发布时间回收缓存
    Gc(GcArgs),
    /// 原名重建专用。用 --dry-run 核对目标及全部版本，再单独传入本次预览的 confirmation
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

#[derive(Parser, Debug, Clone)]
pub struct GcArgs {
    #[arg(long, value_enum, default_value = "json")]
    pub report_format: GcReportFormat,

    /// 完整 GC 事件的 JSONL 审计文件，不受人类显示格式影响。
    #[arg(long, env = "NIXCACHE_GC_REPORT_FILE")]
    pub report_file: Option<PathBuf>,

    /// 每次最多删除 100 个 NAR 包版本，为 GitHub REST 配额预留余量。
    #[arg(long, default_value_t = 100)]
    pub max_deletions: usize,

    /// 只创建并删除空的权限探测产物，不修改缓存与时间账本。
    #[arg(long)]
    pub check_permissions: bool,

    #[command(flatten)]
    pub oci: OciTargetArgs,

    #[command(flatten)]
    pub auth: AuthTokenArgs,

    #[arg(
        long,
        env = "NIXCACHE_RETENTION_DAYS",
        help = "与 D1 一致，保留期固定为三天 [环境变量 NIXCACHE_RETENTION_DAYS]"
    )]
    pub retention_days: Option<u64>,

    #[arg(
        long,
        conflicts_with = "check_permissions",
        env = "NIXCACHE_DRY_RUN",
        help = "只预览回收结果 [环境变量 NIXCACHE_DRY_RUN]"
    )]
    pub dry_run: bool,
}

impl Default for GcArgs {
    fn default() -> Self {
        Self {
            report_format: GcReportFormat::Json,
            report_file: None,
            max_deletions: 100,
            check_permissions: false,
            oci: OciTargetArgs::default(),
            auth: AuthTokenArgs::default(),
            retention_days: None,
            dry_run: false,
        }
    }
}

impl GcArgs {
    pub fn resolve_retention_days(&self) -> u64 {
        self.retention_days.unwrap_or(RETENTION_DAYS)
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
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn inventory_request_budget_is_positive_and_defaults_to_the_original_limit() {
        let args = ["builder", "inventory", "--output", "report.json"];
        let Commands::Inventory { request_budget, .. } = Cli::try_parse_from(args).unwrap().command
        else {
            unreachable!()
        };
        assert_eq!(request_budget.get(), 30_000);
        assert!(Cli::try_parse_from(args.into_iter().chain(["--request-budget", "0"])).is_err());
    }

    #[test]
    fn test_cli_clap_debug_assert() {
        Cli::command().debug_assert();
    }

    #[test]
    fn scopes_are_explicit_and_disjoint() {
        for args in [
            "capture",
            "capture --prepare-private",
            "init --path p",
            "init --build-json b",
            "capture --path p --build-json b",
            "capture --path p",
            "promote",
            "delete-package --repo team/cache",
            "delete-package --confirm",
            "delete-package --repo team/cache --confirm",
            "gc --all",
            "gc --check-permissions --dry-run",
            "gc --policy reachable",
            "build",
            "session init",
            "purge --all",
            "promote --track-uploads",
        ] {
            assert!(
                Cli::try_parse_from(["nixcache"].into_iter().chain(args.split_whitespace()))
                    .is_err(),
                "{args}"
            );
        }
        for args in [
            "init --repo owner/repo",
            "capture --build-session s --build-json b --output-receipt r",
            "delete-package --repo team/cache --dry-run",
            "delete-package --repo team/cache --confirm preview-value",
        ] {
            Cli::try_parse_from(["nixcache"].into_iter().chain(args.split_whitespace())).unwrap();
        }
    }
}
