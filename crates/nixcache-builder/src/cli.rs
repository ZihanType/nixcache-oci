use std::{num::NonZeroUsize, path::PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use nixcache_cli::{
    AuthTokenArgs, CachePolicyArgs, CacheSelectorArgs, ListArgs, OciTargetArgs, PurgeArgs,
    ServerBindArgs, SessionContextArgs, SigningKeyArgs,
};
use nixcache_utils::Env;

use crate::nix::{BuildMode, CaptureMode};

#[derive(Parser, Debug)]
#[command(
    name = "nixcache-builder",
    version,
    about = "OCI-backed Nix Binary Cache Coordinator & Builder"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// 枚举 GHCR 可读版本并按内容摘要统计实际保存大小
    Inventory {
        #[command(flatten)]
        read: ReadArgs,
        /// 单次统计的 HTTP 请求上限，沿用原预算，包含认证、分页、重试与重定向
        #[arg(long, default_value = "30000")]
        request_budget: NonZeroUsize,
    },
    /// 在已提交平台索引中选择一个无引用的小型探针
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
    /// 汇总请求正文计量，保留重试和不完整请求
    Metrics {
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        expected: Option<PathBuf>,
        #[arg(long)]
        output: PathBuf,
    },
    /// 从回环代理下载到全新文件缓存并验证整个运行时闭包
    Verify {
        #[arg(long)]
        receipt: PathBuf,
        #[arg(long, default_value = "http://127.0.0.1:37515")]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        probe_only: bool,
    },
    /// Manage workflow-run session lifecycle (init, capture, clean)
    Session(SessionCli),

    /// Build Nix targets, push NAR blobs, and output a BuildReceipt
    Build(BuildArgs),

    /// Promote workflow run session into the baseline production cache-index
    Promote(PromoteArgs),

    /// List, query, filter, and inspect Nix build cache entries in OCI Registry
    List(ListArgs),

    /// Perform cross-architecture garbage collection on cache-index
    Gc(GcArgs),

    /// Purge, clean, or invalidate specific or all cache entries
    Purge(PurgeArgs),
}

#[derive(Parser, Debug)]
pub struct SessionCli {
    #[command(subcommand)]
    pub command: SessionCommands,
}

#[derive(Subcommand, Debug)]
pub enum SessionCommands {
    /// Initialize local proxy daemon, configure nix substituters, and record store snapshot
    Init(SessionInitArgs),

    /// Capture newly built paths, upload NAR blobs, update run session with CAS, and hot-register
    Capture(SessionCaptureArgs),

    /// Clean up local session snapshot and temporary files
    Clean(SessionCleanArgs),
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SessionInitArgs {
    #[command(flatten)]
    pub oci: OciTargetArgs,

    #[command(flatten)]
    pub bind: ServerBindArgs,

    #[command(flatten)]
    pub session: SessionContextArgs,

    #[command(flatten)]
    pub auth: AuthTokenArgs,

    #[command(flatten)]
    pub signing: SigningKeyArgs,

    #[command(flatten)]
    pub cache: CachePolicyArgs,
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SessionCaptureArgs {
    /// 查询官方元数据，确认仅带第三方签名的路径是否可免上传
    #[arg(long, env = "NIXCACHE_CHECK_OFFICIAL_CACHE", default_value_t = true, action = clap::ArgAction::Set)]
    pub check_official_cache: bool,

    /// 从 nix build --json 读取根产物，捕获范围由 --capture-mode 决定
    #[arg(long)]
    pub build_json: Option<PathBuf>,
    #[arg(long, requires = "build_json")]
    pub probe: Option<String>,
    #[command(flatten)]
    pub oci: OciTargetArgs,

    #[command(flatten)]
    pub session: SessionContextArgs,

    #[command(flatten)]
    pub auth: AuthTokenArgs,

    #[command(flatten)]
    pub signing: SigningKeyArgs,

    /// 目标产物符号链接路径模式 (如 ./result, ./result-*)
    #[arg(long, help = "Out-link path glob patterns [env: NIXCACHE_OUT_LINK]")]
    pub out_link: Option<String>,

    /// 显式 Flake 目标或属性列表 (如 .#app1 .#app2)
    #[arg(
        long,
        help = "Explicit build target expressions [env: NIXCACHE_TARGETS]"
    )]
    pub targets: Option<String>,

    /// 产物捕获模式
    #[arg(long, env = "NIXCACHE_CAPTURE_MODE", value_enum, default_value_t)]
    pub capture_mode: CaptureMode,

    /// 是否开启严格闭包校验
    #[arg(
        long,
        default_missing_value = "true",
        num_args = 0..=1,
        help = "Enforce strict closure validation (default true) [env: NIXCACHE_STRICT_CLOSURE]"
    )]
    pub strict_closure: Option<bool>,

    #[arg(long, help = "Disable strict closure validation")]
    pub no_strict_closure: bool,

    #[arg(
        long,
        help = "Output path for the BuildReceipt JSON file [env: NIXCACHE_OUTPUT_RECEIPT]"
    )]
    pub output_receipt: Option<PathBuf>,

    #[arg(
        long,
        help = "Local proxy URL for hot-registration [env: NIXCACHE_PROXY_URL]"
    )]
    pub proxy_url: Option<String>,

    #[arg(
        long,
        alias = "snapshot-path",
        help = "Path to baseline store paths snapshot [env: NIXCACHE_SNAPSHOT_PATH]"
    )]
    pub snapshot_before: Option<PathBuf>,

    #[arg(
        long,
        help = "Parallel export concurrency [env: NIXCACHE_EXPORT_CONCURRENCY]"
    )]
    pub export_concurrency: Option<usize>,

    #[arg(value_name = "PATHS", help = "Explicit store paths to capture")]
    pub paths: Vec<String>,
}

impl SessionCaptureArgs {
    pub fn resolve_out_link(&self) -> Option<String> {
        self.out_link
            .as_deref()
            .and_then(Env::non_empty_str)
            .map(|s| s.to_string())
            .or_else(|| Env::get("NIXCACHE_OUT_LINK"))
    }

    pub fn resolve_targets(&self) -> Option<String> {
        self.targets
            .as_deref()
            .and_then(Env::non_empty_str)
            .map(|s| s.to_string())
            .or_else(|| Env::get("NIXCACHE_TARGETS"))
    }

    pub fn resolve_strict_closure(&self) -> bool {
        if self.no_strict_closure {
            return false;
        }
        if let Some(s) = self.strict_closure {
            return s;
        }
        Env::get_bool("NIXCACHE_STRICT_CLOSURE").unwrap_or(true)
    }

    pub fn resolve_proxy_url(&self) -> String {
        self.proxy_url
            .as_deref()
            .and_then(Env::non_empty_str)
            .map(|s| s.to_string())
            .or_else(|| Env::get("NIXCACHE_PROXY_URL"))
            .unwrap_or_else(|| "http://127.0.0.1:37515".to_string())
    }

    pub fn resolve_output_receipt(&self) -> Option<PathBuf> {
        self.output_receipt
            .as_deref()
            .and_then(Env::non_empty_path)
            .map(PathBuf::from)
            .or_else(|| Env::get_path("NIXCACHE_OUTPUT_RECEIPT"))
    }

    pub fn resolve_snapshot_before(&self) -> PathBuf {
        self.snapshot_before
            .as_deref()
            .and_then(Env::non_empty_path)
            .map(PathBuf::from)
            .or_else(|| Env::get_path("NIXCACHE_SNAPSHOT_PATH"))
            .unwrap_or_else(|| PathBuf::from("/tmp/nixcache-snapshot-before.txt"))
    }

    pub fn resolve_export_concurrency(&self) -> usize {
        self.export_concurrency
            .or_else(|| Env::parse("NIXCACHE_EXPORT_CONCURRENCY"))
            .unwrap_or_else(|| {
                let cpus = num_cpus::get();
                match cpus {
                    0..=2 => 2,
                    3..=4 => 3,
                    _ => 4,
                }
            })
    }
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SessionCleanArgs {
    #[arg(
        long,
        help = "Path to store paths snapshot to remove [env: NIXCACHE_SNAPSHOT_PATH]"
    )]
    pub snapshot_path: Option<PathBuf>,
}

impl SessionCleanArgs {
    pub fn resolve_snapshot_path(&self) -> PathBuf {
        self.snapshot_path
            .as_deref()
            .and_then(Env::non_empty_path)
            .map(PathBuf::from)
            .or_else(|| Env::get_path("NIXCACHE_SNAPSHOT_PATH"))
            .unwrap_or_else(|| PathBuf::from("/tmp/nixcache-snapshot-before.txt"))
    }
}

#[derive(Parser, Debug, Clone, Default)]
pub struct BuildArgs {
    /// 查询官方元数据，确认仅带第三方签名的路径是否可免上传
    #[arg(long, env = "NIXCACHE_CHECK_OFFICIAL_CACHE", default_value_t = true, action = clap::ArgAction::Set)]
    pub check_official_cache: bool,

    #[command(flatten)]
    pub oci: OciTargetArgs,

    #[command(flatten)]
    pub auth: AuthTokenArgs,

    #[command(flatten)]
    pub signing: SigningKeyArgs,

    #[arg(
        long,
        help = "Target platform system architecture (e.g., x86_64-linux) [env: NIXCACHE_SYSTEM]"
    )]
    pub system: Option<String>,

    #[arg(long, help = "Build mode (flake / non-flake) [env: NIXCACHE_MODE]")]
    pub mode: Option<BuildMode>,

    #[arg(long, help = "Path to the flake directory [env: NIXCACHE_FLAKE_PATH]")]
    pub flake_path: Option<String>,

    #[arg(
        long,
        help = "Fallback path for configuration directory [env: NIXCACHE_CONFIG_DIR]"
    )]
    pub config_dir: Option<String>,

    #[arg(long, help = "Target file for non-flake build [env: NIXCACHE_FILE]")]
    pub file: Option<String>,

    #[arg(
        long,
        help = "Attributes to build (comma or space separated) [env: NIXCACHE_ATTRIBUTES]"
    )]
    pub attributes: Option<String>,

    #[arg(
        long,
        help = "Output path for the BuildReceipt JSON file [env: NIXCACHE_OUTPUT_RECEIPT]"
    )]
    pub output_receipt: Option<PathBuf>,

    #[arg(
        long,
        default_missing_value = "true",
        num_args = 0..=1,
        help = "Strict error handling mode (default true) [env: NIXCACHE_STRICT]"
    )]
    pub strict: Option<bool>,

    #[arg(long, help = "Disable strict error handling mode")]
    pub no_strict: bool,

    #[arg(
        long,
        help = "Parallel export concurrency [env: NIXCACHE_EXPORT_CONCURRENCY]"
    )]
    pub export_concurrency: Option<usize>,
}

impl BuildArgs {
    pub fn resolve_system(&self) -> Option<String> {
        self.system
            .as_deref()
            .and_then(Env::non_empty_str)
            .map(|s| s.to_string())
            .or_else(|| Env::get("NIXCACHE_SYSTEM"))
    }

    pub fn resolve_mode(&self) -> BuildMode {
        self.mode
            .or_else(|| Env::parse("NIXCACHE_MODE"))
            .unwrap_or(BuildMode::Flake)
    }

    pub fn resolve_flake_path(&self) -> String {
        self.flake_path
            .as_deref()
            .and_then(Env::non_empty_str)
            .or_else(|| self.config_dir.as_deref().and_then(Env::non_empty_str))
            .map(|s| s.to_string())
            .or_else(|| Env::get_first(&["NIXCACHE_FLAKE_PATH", "NIXCACHE_CONFIG_DIR"]))
            .unwrap_or_else(|| ".".to_string())
    }

    pub fn resolve_file(&self) -> String {
        self.file
            .as_deref()
            .and_then(Env::non_empty_str)
            .map(|s| s.to_string())
            .or_else(|| Env::get("NIXCACHE_FILE"))
            .unwrap_or_else(|| "default.nix".to_string())
    }

    pub fn resolve_attributes(&self) -> Vec<String> {
        let attr_str = self
            .attributes
            .as_deref()
            .and_then(Env::non_empty_str)
            .map(|s| s.to_string())
            .or_else(|| Env::get("NIXCACHE_ATTRIBUTES"))
            .unwrap_or_default();

        attr_str
            .split([' ', ','])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn resolve_output_receipt(&self, system_name: Option<&str>) -> PathBuf {
        self.output_receipt
            .as_deref()
            .and_then(Env::non_empty_path)
            .map(PathBuf::from)
            .or_else(|| Env::get_path("NIXCACHE_OUTPUT_RECEIPT"))
            .unwrap_or_else(|| {
                let default_name = format!("receipt-{}.json", system_name.unwrap_or("output"));
                PathBuf::from(default_name)
            })
    }

    pub fn resolve_strict(&self) -> bool {
        if self.no_strict {
            return false;
        }
        if let Some(s) = self.strict {
            return s;
        }
        Env::get_bool("NIXCACHE_STRICT").unwrap_or(true)
    }

    pub fn resolve_export_concurrency(&self) -> usize {
        self.export_concurrency
            .or_else(|| Env::parse("NIXCACHE_EXPORT_CONCURRENCY"))
            .unwrap_or_else(|| {
                let cpus = num_cpus::get();
                match cpus {
                    0..=2 => 2,
                    3..=4 => 3,
                    _ => 4,
                }
            })
    }
}

#[derive(Parser, Debug, Clone, Default)]
pub struct PromoteArgs {
    /// 启用成功发布的上传时间账本；要求当前版本 capture 生成的回执。
    #[arg(long)]
    pub track_uploads: bool,

    #[command(flatten)]
    pub oci: OciTargetArgs,

    #[command(flatten)]
    pub auth: AuthTokenArgs,

    #[arg(
        long,
        help = "Directory containing BuildReceipt JSON files [env: NIXCACHE_RECEIPTS_DIR]"
    )]
    pub receipts_dir: Option<PathBuf>,

    #[arg(
        long = "receipt",
        help = "Individual BuildReceipt JSON file(s) to merge"
    )]
    pub receipts: Vec<PathBuf>,

    #[arg(value_name = "PATHS", help = "Receipt files or directories to merge")]
    pub positional_paths: Vec<PathBuf>,

    #[arg(
        long,
        help = "Target OCI tag for production baseline [env: NIXCACHE_TARGET_TAG]"
    )]
    pub target_tag: Option<String>,
}

impl PromoteArgs {
    pub fn resolve_target_tag(&self) -> String {
        self.target_tag
            .as_deref()
            .and_then(Env::non_empty_str)
            .map(|s| s.to_string())
            .or_else(|| Env::get("NIXCACHE_TARGET_TAG"))
            .unwrap_or_else(|| "cache-index".to_string())
    }

    pub fn resolve_receipt_paths(&self) -> Vec<PathBuf> {
        let receipts_dir = self
            .receipts_dir
            .as_deref()
            .and_then(Env::non_empty_path)
            .map(PathBuf::from)
            .or_else(|| Env::get_path("NIXCACHE_RECEIPTS_DIR"));

        let mut paths = self.receipts.clone();
        if let Some(dir) = receipts_dir {
            paths.push(dir);
        }
        paths.extend(self.positional_paths.clone());
        paths
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum GcPolicy {
    #[default]
    Reachable,
    LastUploaded,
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

    #[arg(long, value_enum, default_value = "reachable")]
    pub policy: GcPolicy,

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
        help = "Retention days for garbage collection [env: NIXCACHE_RETENTION_DAYS]"
    )]
    pub retention_days: Option<u64>,

    #[arg(
        long,
        help = "Attempt physical OCI blob deletion [env: NIXCACHE_DELETE_BLOBS]"
    )]
    pub delete_blobs: bool,

    #[arg(
        long,
        default_missing_value = "true",
        num_args = 0..=1,
        help = "Strict error handling mode (default true) [env: NIXCACHE_STRICT]"
    )]
    pub strict: Option<bool>,

    #[arg(long, help = "Disable strict error handling mode")]
    pub no_strict: bool,

    #[arg(long, help = "Dry run mode for garbage collection")]
    pub dry_run: bool,
}

impl Default for GcArgs {
    fn default() -> Self {
        Self {
            policy: GcPolicy::Reachable,
            report_format: GcReportFormat::Json,
            report_file: None,
            max_deletions: 100,
            check_permissions: false,
            oci: OciTargetArgs::default(),
            auth: AuthTokenArgs::default(),
            retention_days: None,
            delete_blobs: false,
            strict: None,
            no_strict: false,
            dry_run: false,
        }
    }
}

impl GcArgs {
    pub fn resolve_retention_days(&self) -> u64 {
        self.retention_days
            .or_else(|| Env::parse("NIXCACHE_RETENTION_DAYS"))
            .unwrap_or(30)
    }

    pub fn resolve_delete_blobs(&self) -> bool {
        if self.delete_blobs {
            return true;
        }
        Env::get_bool("NIXCACHE_DELETE_BLOBS").unwrap_or(false)
    }

    pub fn resolve_strict(&self) -> bool {
        if self.no_strict {
            return false;
        }
        if let Some(s) = self.strict {
            return s;
        }
        Env::get_bool("NIXCACHE_STRICT").unwrap_or(true)
    }

    pub fn to_purge_args(&self) -> PurgeArgs {
        PurgeArgs {
            oci: self.oci.clone(),
            auth: self.auth.clone(),
            selector: CacheSelectorArgs {
                older_than: Some(format!("{}d", self.resolve_retention_days())),
                protect_gc_roots: true,
                cascade: Some("exact".to_string()),
                ..Default::default()
            },
            delete_blobs: self.resolve_delete_blobs(),
            strict: Some(self.resolve_strict()),
            no_strict: self.no_strict,
            dry_run: self.dry_run,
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
    fn official_cache_check_defaults_on_for_both_capture_entry_points() {
        for args in [
            vec!["builder", "build"],
            vec!["builder", "session", "capture"],
        ] {
            let enabled = |args: Vec<&str>| match Cli::try_parse_from(args).unwrap().command {
                Commands::Build(a) => a.check_official_cache,
                Commands::Session(SessionCli {
                    command: SessionCommands::Capture(a),
                }) => a.check_official_cache,
                _ => unreachable!(),
            };
            assert!(enabled(args.clone()));
            assert!(!enabled(
                args.into_iter()
                    .chain(["--check-official-cache=false"])
                    .collect()
            ));
        }
    }

    #[test]
    fn test_build_args_strict_resolution() {
        let default_args = BuildArgs::default();
        assert!(default_args.resolve_strict());

        let strict_disabled = BuildArgs {
            no_strict: true,
            ..Default::default()
        };
        assert!(!strict_disabled.resolve_strict());

        let strict_explicit_false = BuildArgs {
            strict: Some(false),
            ..Default::default()
        };
        assert!(!strict_explicit_false.resolve_strict());

        let strict_explicit_true = BuildArgs {
            strict: Some(true),
            ..Default::default()
        };
        assert!(strict_explicit_true.resolve_strict());
    }

    #[test]
    fn test_build_args_clap_parse_strict_flag() {
        let parsed = Cli::try_parse_from(["nixcache-builder", "build", "--strict"]).unwrap();
        match parsed.command {
            Commands::Build(args) => {
                assert_eq!(args.strict, Some(true));
                assert!(args.resolve_strict());
            }
            _ => panic!("Expected build command"),
        }

        let parsed_no_strict =
            Cli::try_parse_from(["nixcache-builder", "build", "--no-strict"]).unwrap();
        match parsed_no_strict.command {
            Commands::Build(args) => {
                assert_eq!(args.strict, None);
                assert!(args.no_strict);
                assert!(!args.resolve_strict());
            }
            _ => panic!("Expected build command"),
        }
    }

    #[test]
    fn test_session_capture_args_resolution() {
        let default_args = SessionCaptureArgs::default();
        assert_eq!(default_args.capture_mode, CaptureMode::RuntimeClosure);
        assert!(default_args.resolve_strict_closure());
        assert_eq!(default_args.resolve_out_link(), None);
        assert_eq!(default_args.resolve_targets(), None);

        let custom_args = SessionCaptureArgs {
            out_link: Some("./result*".to_string()),
            targets: Some(".#app1 .#app2".to_string()),
            capture_mode: CaptureMode::BuildClosure,
            strict_closure: Some(false),
            ..Default::default()
        };
        assert_eq!(custom_args.capture_mode, CaptureMode::BuildClosure);
        assert!(!custom_args.resolve_strict_closure());
        assert_eq!(custom_args.resolve_out_link().as_deref(), Some("./result*"));
        assert_eq!(
            custom_args.resolve_targets().as_deref(),
            Some(".#app1 .#app2")
        );

        let no_strict_args = SessionCaptureArgs {
            no_strict_closure: true,
            ..Default::default()
        };
        assert!(!no_strict_args.resolve_strict_closure());
    }

    #[test]
    fn test_session_capture_args_clap_parse() {
        let parsed = Cli::try_parse_from([
            "nixcache-builder",
            "session",
            "capture",
            "--out-link",
            "./result-app*",
            "--targets",
            ".#my-app",
            "--capture-mode",
            "roots-only",
            "--no-strict-closure",
        ])
        .unwrap();

        match parsed.command {
            Commands::Session(session_cli) => match session_cli.command {
                SessionCommands::Capture(args) => {
                    assert_eq!(args.out_link.as_deref(), Some("./result-app*"));
                    assert_eq!(args.targets.as_deref(), Some(".#my-app"));
                    assert_eq!(args.capture_mode, CaptureMode::RootsOnly);
                    assert!(args.no_strict_closure);
                    assert!(!args.resolve_strict_closure());
                }
                _ => panic!("Expected capture command"),
            },
            _ => panic!("Expected session command"),
        }
    }
}
