//! 权限探测只接收目标和认证参数，执行与预览必须携带完整的回收策略。
use std::{
    num::{NonZeroU32, NonZeroUsize, ParseIntError},
    path::PathBuf,
    str::FromStr,
};

use clap::{Args, Error, ValueEnum, error::ErrorKind};
use error2::prelude::*;

use crate::options::{AuthTokenArgs, OciTargetArgs, args::parsed_args};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum GcReportFormat {
    #[default]
    Json,
    Human,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mode {
    DryRun,
    Apply,
    CheckPermissions,
}

#[derive(Debug, Error2)]
pub(crate) enum NumberError {
    #[error2(display("请指定正整数"))]
    Invalid {
        source: ParseIntError,
        backtrace: Backtrace,
    },
    #[error2(display("保留天数超出可计算范围"))]
    Overflow { backtrace: Backtrace },
}

// retention_cutoff 使用有符号的整天数。具体时刻能否回推到目标日期由回收开始时核对。
fn days(value: &str) -> Result<NonZeroU32, NumberError> {
    let days = value.parse::<NonZeroU32>().context(Invalid2)?;
    i32::try_from(days.get()).map_err(|_| Overflow2.build())?;
    Ok(days)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RetentionDays(NonZeroU32);
#[derive(Debug, Clone, Copy)]
pub(crate) struct SnapshotDays(NonZeroU32);
#[derive(Debug, Clone, Copy)]
pub(crate) struct DeletionLimit(NonZeroUsize);

impl FromStr for RetentionDays {
    type Err = NumberError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        days(text).attach().map(Self)
    }
}
impl FromStr for SnapshotDays {
    type Err = NumberError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        days(text).attach().map(Self)
    }
}
impl FromStr for DeletionLimit {
    type Err = ParseIntError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.parse().map(Self)
    }
}

impl RetentionDays {
    pub(crate) fn get(self) -> u64 {
        self.0.get().into()
    }
}
impl SnapshotDays {
    pub(crate) fn get(self) -> u64 {
        self.0.get().into()
    }
}
impl DeletionLimit {
    pub(crate) fn get(self) -> usize {
        self.0.get()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct GcDelivery {
    pub(crate) report: PathBuf,
    pub(crate) output: PathBuf,
    pub(crate) summary: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) struct GcPolicy {
    pub(crate) delivery: Option<GcDelivery>,
    pub(crate) retention_days: RetentionDays,
    pub(crate) snapshot_retention_days: SnapshotDays,
    pub(crate) max_deletions: DeletionLimit,
    pub(crate) report_format: GcReportFormat,
    pub(crate) report_file: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub(crate) enum GcOperation {
    CheckPermissions,
    Apply(GcPolicy),
    DryRun(GcPolicy),
}

#[derive(Debug, Clone)]
pub struct GcArgs {
    pub(crate) operation: GcOperation,
    pub(crate) oci: OciTargetArgs,
    pub(crate) auth: AuthTokenArgs,
}

#[derive(Args)]
struct Raw {
    /// 明确选择预览、实际回收或权限探测
    #[arg(long, value_enum)]
    mode: Mode,
    /// 回收报告格式，默认 JSON
    #[arg(long, value_enum)]
    report_format: Option<GcReportFormat>,
    /// 完整 GC 事件的 JSONL 审计文件
    #[arg(long)]
    report_file: Option<PathBuf>,
    /// 工作流交付的加密 JSONL 报告
    #[arg(long, conflicts_with_all = ["report_format","report_file"], requires_all = ["github_output","summary","artifact_key_file","run_repository","run_id","run_attempt"])]
    sealed_report: Option<PathBuf>,
    #[arg(long, requires = "sealed_report")]
    github_output: Option<PathBuf>,
    #[arg(long, requires = "sealed_report")]
    summary: Option<PathBuf>,
    /// 单次删除路径清单与历史快照的总数上限
    #[arg(long,required_if_eq_any=[("mode","apply"),("mode","dry-run")])]
    max_deletions: Option<DeletionLimit>,
    #[command(flatten)]
    oci: OciTargetArgs,
    #[command(flatten)]
    auth: AuthTokenArgs,
    /// 已发布产物和未登记归档的保留天数
    #[arg(long,required_if_eq_any=[("mode","apply"),("mode","dry-run")])]
    retention_days: Option<RetentionDays>,
    /// 历史元数据快照自创建起的保留天数
    #[arg(long,required_if_eq_any=[("mode","apply"),("mode","dry-run")])]
    snapshot_retention_days: Option<SnapshotDays>,
}

impl TryFrom<Raw> for GcArgs {
    type Error = Error;

    fn try_from(raw: Raw) -> Result<Self, Error> {
        let operation = match raw.mode {
            Mode::CheckPermissions => {
                if raw.max_deletions.is_some()
                    || raw.retention_days.is_some()
                    || raw.snapshot_retention_days.is_some()
                    || raw.report_file.is_some()
                    || raw.sealed_report.is_some()
                    || raw.report_format.is_some()
                {
                    return Err(Error::raw(
                        ErrorKind::ArgumentConflict,
                        "--mode check-permissions 不接受保留天数、删除上限和回收报告参数",
                    ));
                }
                GcOperation::CheckPermissions
            }
            Mode::Apply | Mode::DryRun => {
                let missing = |parameter: &str| {
                    Error::raw(
                        ErrorKind::MissingRequiredArgument,
                        format!("缺少 {parameter}"),
                    )
                };
                let delivery = match raw.sealed_report.zip(raw.github_output).zip(raw.summary) {
                    Some(((report, output), summary)) => {
                        if report
                            .to_str()
                            .is_none_or(|path| path.contains(['\r', '\n']))
                        {
                            return Err(Error::raw(ErrorKind::InvalidValue, "回收报告文件名无效"));
                        }
                        Some(GcDelivery {
                            report,
                            output,
                            summary,
                        })
                    }
                    None => None,
                };
                let policy = GcPolicy {
                    retention_days: raw
                        .retention_days
                        .ok_or_else(|| missing("--retention-days"))?,
                    snapshot_retention_days: raw
                        .snapshot_retention_days
                        .ok_or_else(|| missing("--snapshot-retention-days"))?,
                    max_deletions: raw
                        .max_deletions
                        .ok_or_else(|| missing("--max-deletions"))?,
                    report_format: if delivery.is_some() {
                        GcReportFormat::Human
                    } else {
                        raw.report_format.unwrap_or_default()
                    },
                    delivery,
                    report_file: raw.report_file,
                };
                if matches!(raw.mode, Mode::Apply) {
                    GcOperation::Apply(policy)
                } else {
                    GcOperation::DryRun(policy)
                }
            }
        };
        Ok(Self {
            operation,
            oci: raw.oci,
            auth: raw.auth,
        })
    }
}

parsed_args!(GcArgs, Raw);

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::GcOperation;
    use crate::cli::{Cli, Commands};

    #[test]
    fn permission_probe_cannot_carry_a_policy_or_a_report() {
        let base = [
            "nixcache",
            "gc",
            "--repo",
            "owner/repo",
            "--mode",
            "check-permissions",
        ];
        for (name, value) in [
            ("--retention-days", "1"),
            ("--snapshot-retention-days", "2"),
            ("--max-deletions", "3"),
            ("--report-format", "json"),
            ("--report-file", "out.jsonl"),
        ] {
            assert!(Cli::try_parse_from(base.into_iter().chain([name, value])).is_err());
        }
    }

    #[test]
    fn encrypted_delivery_is_atomic_and_incompatible_with_local_reports() {
        let args = [
            "nixcache",
            "gc",
            "--repo",
            "owner/repo",
            "--mode",
            "dry-run",
            "--max-deletions",
            "1",
            "--retention-days",
            "7",
            "--snapshot-retention-days",
            "3",
            "--run-repository",
            "owner/test",
            "--run-id",
            "11",
            "--run-attempt",
            "2",
            "--artifact-key-file",
            "key",
            "--sealed-report",
            "gc.enc",
            "--summary",
            "summary",
            "--github-output",
            "output",
        ];
        assert!(Cli::try_parse_from(args).is_ok());
        assert!(Cli::try_parse_from(args.into_iter().chain(["--report-file", "local"])).is_err());
        assert!(Cli::try_parse_from(&args[..args.len().saturating_sub(2)]).is_err());
        for invalid in ["0", "typo", "-1", ""] {
            let mut test = args;
            test[7] = invalid;
            assert!(Cli::try_parse_from(test).is_err());
        }
    }

    #[test]
    fn complete_policy_is_required_and_uses_distinct_limits() {
        let base = [
            "nixcache",
            "gc",
            "--repo",
            "owner/repo",
            "--mode",
            "apply",
            "--max-deletions",
            "2",
            "--snapshot-retention-days",
            "7",
            "--retention-days",
        ];
        for value in ["0", "-1", "2147483648"] {
            assert!(Cli::try_parse_from(base.into_iter().chain([value])).is_err());
        }
        let Commands::Gc(args) = Cli::try_parse_from(base.into_iter().chain(["3"]))
            .unwrap()
            .command
        else {
            unreachable!()
        };
        let GcOperation::Apply(policy) = args.operation else {
            unreachable!()
        };
        assert_eq!(policy.retention_days.get(), 3);
        assert_eq!(policy.snapshot_retention_days.get(), 7);
        assert_eq!(policy.max_deletions.get(), 2);
    }
}
