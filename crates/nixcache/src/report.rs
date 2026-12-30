//! 本地历史查询。只有聚合后的数值能进入终端、JSON 和离线页面。
use crate::error::builder_error;
use error2::prelude::*;
use nixcache_core::json::json_error;
use nixcache_core::{cli_result, public_warning};
mod input;
mod simulate;

use crate::display::format_percent;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Display, Formatter},
    fs, io,
    num::{NonZeroU64, NonZeroU128},
    path::PathBuf,
    process::ExitStatus,
};

use clap::{Args, ValueEnum};
use nixcache_core::Repository;
use nixcache_core::{NarDigest, RunAttempt, RunId, StoreHash, json::JsonError};
use num_bigint::{BigInt, TryFromBigIntError};
use num_rational::BigRational;
use num_traits::{CheckedMul, ToPrimitive};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{to_string, to_string_pretty};
use time::{Duration, Time, UtcDateTime};

use crate::{BuilderError, artifact::ArtifactError, inputs::Inputs, options::AuthTokenArgs};
use simulate::Simulation;

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum ReportError {
    #[error2(display("历史报告计数溢出"))]
    CountOverflow { backtrace: Backtrace },
    #[error2(display("报告日期超出可表示范围"))]
    DateOverflow { backtrace: Backtrace },
    #[error2(display("复用百分比无法表示"))]
    Ratio { backtrace: Backtrace },
    #[error2(display("百分比的显示值超出范围"))]
    PercentDigits {
        source: TryFromBigIntError<BigInt>,
        backtrace: Backtrace,
    },
    #[error2(display("保留模拟样本为空或累计量溢出"))]
    Simulation { backtrace: Backtrace },
    #[error2(display("需要 SHA-256 十六进制摘要"))]
    InvalidHash { backtrace: Backtrace },
    #[error2(display("无效采集时间"))]
    InvalidTime { backtrace: Backtrace },
    #[error2(display("探针来源与用途不符"))]
    ProbeSource { backtrace: Backtrace },
    #[error2(display("缺少归档摘要或保存大小"))]
    ArchiveFields { backtrace: Backtrace },
    #[error2(display("无法读取报告密钥或认证附件"))]
    Artifact { source: ArtifactError },
    #[error2(display("读取报告失败"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("GitHub CLI 退出状态 {value}"))]
    Github {
        value: ExitStatus,
        backtrace: Backtrace,
    },
    #[error2(display("报告文件是符号链接"))]
    Symlink { backtrace: Backtrace },
    #[error2(display("报告格式无效，{source}"))]
    Json { source: JsonError },
    #[error2(display("观测平台重复"))]
    DuplicateSystem { backtrace: Backtrace },
    #[error2(display("同一平台的同一路径有相互冲突的观测"))]
    ConflictingPath {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("观测尝试编号 {expected} 晚于附件尝试编号 {actual}"))]
    FutureAttempt {
        expected: RunAttempt,
        actual: RunAttempt,
        backtrace: Backtrace,
    },
    #[error2(display("观测未列出参与平台"))]
    NoPlatforms { backtrace: Backtrace },
    #[error2(display("{day} 的上传字节总量超过 u128 范围"))]
    UploadOverflow { day: String, backtrace: Backtrace },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Kind {
    /// 用 gh 查询上传量和存储盘点
    Uploads,
    /// 用 gh 查询缓存覆盖率与实际复用率
    Reuse,
    /// 用 gh 读取观测记录并模拟保留策略
    Retention,
    /// 汇总构建观测统计
    Overview,
}

#[derive(Args, Debug)]
pub struct ReportArgs {
    #[arg(value_enum)]
    kind: Kind,
    /// 从北京时间当日向前计算的自然日数
    #[arg(long,default_value_t=14,value_parser=clap::value_parser!(u16).range(1..=93))]
    days: u16,
    /// 保存缓存工作流的 GitHub 仓库
    #[arg(long)]
    repo: Repository,
    #[command(flatten)]
    auth: AuthTokenArgs,
    /// 从加密备份读取本地附件密钥
    #[arg(long, conflicts_with_all = ["artifact_key_file", "artifact_key_stored"])]
    backup: Option<PathBuf>,
    /// 向标准输出写入汇总 JSON
    #[arg(long)]
    json: bool,
    /// 将图表和统计保存在一个离线文件内
    #[arg(long)]
    html: Option<PathBuf>,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
enum Purpose {
    Regular,
    Prewarm,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum System {
    #[serde(rename(deserialize = "x86_64-linux", serialize = "Linux"))]
    Linux,
    #[serde(rename(deserialize = "aarch64-darwin", serialize = "macOS"))]
    Mac,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Group<T> {
    One(T),
    All,
}

impl<T: Serialize> Serialize for Group<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::One(value) => value.serialize(s),
            Self::All => s.serialize_str("all"),
        }
    }
}

impl Display for System {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Linux => "Linux",
            Self::Mac => "macOS",
        })
    }
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
enum Issue {
    #[error2(display("第 {page} 页附件清单缺失，{source}"))]
    Listing { page: usize, source: ReportError },
    #[error2(display("{value}缺失，附件无运行编号"))]
    MissingRun {
        value: &'static str,
        backtrace: Backtrace,
    },
    #[error2(display("第 {index} 份{label}缺失，{source}"))]
    Attachment {
        index: usize,
        label: &'static str,
        source: ReportError,
    },
    #[error2(display("{value} 缺少部分平台数据"))]
    Platform { value: String, backtrace: Backtrace },
    #[error2(display("{day} {system} 缺少构建耗时"))]
    Timing {
        day: String,
        system: System,
        backtrace: Backtrace,
    },
    #[error2(display("{day} {system} 缺少构建前基线"))]
    Baseline {
        day: String,
        system: System,
        backtrace: Backtrace,
    },
    #[error2(display("{value} 上传量仅为下限"))]
    Uploads { value: String, backtrace: Backtrace },
    #[error2(display("{value} 存储盘点不完整"))]
    Inventory { value: String, backtrace: Backtrace },
    #[error2(display("完整观测不足 14 个自然日，暂不评估保留策略"))]
    Insufficient { backtrace: Backtrace },
    #[error2(display("{label} 覆盖 {days} / {expected} 天，未观测日期不计为零"))]
    Coverage {
        label: &'static str,
        days: usize,
        expected: u16,
        backtrace: Backtrace,
    },
}

impl Serialize for Issue {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

#[must_use]
struct Observation {
    purpose: Purpose,
    platforms: Vec<Platform>,
    missing: Vec<System>,
}

struct Platform {
    system: System,
    paths: input::Paths,
    attempt: RunAttempt,
    input: Option<InputHash>,
    baseline: Option<BaselineHash>,
    timing: Option<Timing>,
}

#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord, Clone)]
#[serde(try_from = "String")]
struct InputHash(String);
#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord, Clone)]
#[serde(try_from = "String")]
struct BaselineHash(String);

fn check_hash(hash: String) -> Result<String, ReportError> {
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return report_error::InvalidHash2.fail();
    }
    Ok(hash)
}

impl TryFrom<String> for InputHash {
    type Error = ReportError;
    fn try_from(hash: String) -> Result<Self, Self::Error> {
        check_hash(hash).attach().map(Self)
    }
}
impl TryFrom<String> for BaselineHash {
    type Error = ReportError;
    fn try_from(hash: String) -> Result<Self, Self::Error> {
        check_hash(hash).attach().map(Self)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Timing {
    build_ms: Option<u64>,
    finish_ms: Option<u64>,
    upload_bytes: Option<u64>,
    overlap_ms: Option<u64>,
    latency_ms: Vec<u64>,
    unknown: u64,
}
#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Source {
    Local,
    Missing,
    Private,
    CrossRunner,
    Rerun,
    Built,
    Other,
    Probe,
    Unknown,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Role {
    Runtime,
    Build,
    Probe,
}

#[derive(PartialEq, Eq)]
struct Item {
    id: StoreHash,
    role: Role,
    bytes: NonZeroU64,
    source: Source,
    covered: bool,
    archive: Option<(NarDigest, NonZeroU64)>,
    refs: Vec<StoreHash>,
}

#[derive(Default, Serialize)]
struct Counts {
    needed: u128,
    covered: u128,
    added: u128,
    private: u128,
    #[serde(rename = "crossRunner")]
    cross_runner: u128,
    rerun: u128,
    built: u128,
    cached: u128,
    unknown: u128,
    missing: u128,
}
impl Counts {
    fn add(&mut self, item: &Item, n: u128) -> Result<(), ReportError> {
        let add = |total: &mut u128| {
            *total = total.checked_add(n).context(report_error::CountOverflow2)?;
            Ok::<_, ReportError>(())
        };
        add(&mut self.needed).attach()?;
        if item.covered {
            add(&mut self.covered).attach()?;
        }
        match item.source {
            Source::Local | Source::Probe => return Ok(()),
            Source::Missing => return add(&mut self.missing).attach(),
            Source::Private | Source::CrossRunner | Source::Rerun => {
                add(&mut self.private).attach()?;
                add(&mut self.cached).attach()?;
                if item.source == Source::CrossRunner {
                    add(&mut self.cross_runner).attach()?;
                }
                if item.source == Source::Rerun {
                    add(&mut self.rerun).attach()?;
                }
            }
            Source::Built => add(&mut self.built).attach()?,
            Source::Other => add(&mut self.cached).attach()?,
            Source::Unknown => add(&mut self.unknown).attach()?,
        }
        add(&mut self.added).attach()
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(transparent)]
struct Rate {
    value: f64,
    #[serde(skip)]
    tenths: u128,
}

fn ratio(n: u128, d: u128) -> Result<Option<Rate>, ReportError> {
    let Some(d) = NonZeroU128::new(d) else {
        return Ok(None);
    };
    // 分子和分母都可能占满 128 位。先精确放大，文本按中点取偶舍入。
    let fraction = BigRational::new(BigInt::from(n), BigInt::from(d.get()));
    let percent = fraction
        .checked_mul(&BigRational::from_integer(100.into()))
        .context(report_error::Ratio2)?;
    let scaled = percent
        .checked_mul(&BigRational::from_integer(10.into()))
        .context(report_error::Ratio2)?;
    let whole = u128::try_from(scaled.to_integer()).context(report_error::PercentDigits2)?;
    let half = BigRational::new(1.into(), 2.into());
    let tenths = if scaled.fract() == half && whole.is_multiple_of(2) {
        whole
    } else {
        u128::try_from(scaled.round().to_integer()).context(report_error::PercentDigits2)?
    };
    let value = percent.to_f64().context(report_error::Ratio2)?;
    Ok(Some(Rate { value, tenths }))
}

#[derive(Serialize)]
struct Rates {
    coverage: Option<Rate>,
    private: Option<Rate>,
    all: Option<Rate>,
    counts: Counts,
}

impl TryFrom<Counts> for Rates {
    type Error = ReportError;
    fn try_from(c: Counts) -> Result<Self, Self::Error> {
        Ok(Self {
            coverage: ratio(c.covered, c.needed).attach()?,
            private: ratio(c.private, c.added).attach()?,
            all: ratio(c.cached, c.added).attach()?,
            counts: c,
        })
    }
}

#[derive(Serialize)]
struct Reuse {
    day: String,
    platform: Group<System>,
    purpose: Group<Purpose>,
    paths: Rates,
    bytes: Rates,
}
type Groups = BTreeMap<(String, Group<System>, Group<Purpose>), (Counts, Counts)>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Sample {
    day: String,
    platform: System,
    purpose: Purpose,
    run: usize,
    attempt: RunAttempt,
    input_group: Option<usize>,
    cache_group: Option<usize>,
    build_ms: Option<u64>,
    finish_ms: Option<u64>,
    upload_bytes: Option<u64>,
    overlap_ms: Option<u64>,
    #[serde(rename = "latencyP50Ms")]
    latency_p50_ms: Option<u64>,
    #[serde(rename = "latencyP99Ms")]
    latency_p99_ms: Option<u64>,
    known: usize,
    unknown: u64,
}

#[derive(Default)]
struct Samples {
    inputs: BTreeMap<InputHash, usize>,
    states: BTreeMap<BaselineHash, usize>,
    timing: Vec<Sample>,
}

fn number<T: Ord + Clone>(
    map: &mut BTreeMap<T, usize>,
    key: &Option<T>,
) -> Result<Option<usize>, ReportError> {
    let Some(key) = key else { return Ok(None) };
    let next = map
        .len()
        .checked_add(1)
        .context(report_error::CountOverflow2)?;
    Ok(Some(*map.entry(key.clone()).or_insert(next)))
}

fn group(
    groups: &mut Groups,
    day: &str,
    obs: &Observation,
    issues: &mut Vec<Issue>,
    samples: &mut Samples,
    run: usize,
    attempt: RunAttempt,
) -> Result<(), ReportError> {
    if !obs.missing.is_empty() {
        issues.push(issue::Platform2 { value: day }.build());
    }
    for platform in &obs.platforms {
        let system = platform.system;
        // 沿用平台回执仍参加整轮续期模拟，但没有新增一次构建和上传。
        if platform.attempt != attempt {
            continue;
        }
        if let Some(t) = &platform.timing {
            let mut values = t.latency_ms.clone();
            values.sort_unstable();
            let percentile = |p: usize| -> Result<_, ReportError> {
                let rank = values
                    .len()
                    .checked_mul(p)
                    .context(report_error::CountOverflow2)?
                    .div_ceil(100);
                Ok(rank
                    .checked_sub(1)
                    .and_then(|index| values.get(index))
                    .copied())
            };
            samples.timing.push(Sample {
                day: day.into(),
                platform: system,
                purpose: obs.purpose,
                run,
                attempt: platform.attempt,
                input_group: number(&mut samples.inputs, &platform.input).attach()?,
                cache_group: number(&mut samples.states, &platform.baseline).attach()?,
                build_ms: t.build_ms,
                finish_ms: t.finish_ms,
                upload_bytes: t.upload_bytes,
                overlap_ms: t.overlap_ms,
                latency_p50_ms: percentile(50).attach()?,
                latency_p99_ms: percentile(99).attach()?,
                known: values.len(),
                unknown: t.unknown,
            });
        } else {
            issues.push(issue::Timing2 { day, system }.build());
        }
        let mut missing = false;
        for p in platform.paths.iter() {
            if p.role == Role::Probe {
                continue;
            }
            missing |= p.source == Source::Missing;
            for purpose in [Group::One(obs.purpose), Group::All] {
                for label in [Group::One(system), Group::All] {
                    let (paths, bytes) =
                        groups.entry((day.to_owned(), label, purpose)).or_default();
                    paths.add(p, 1).attach()?;
                    bytes.add(p, u128::from(p.bytes.get())).attach()?;
                }
            }
        }
        if missing {
            issues.push(issue::Baseline2 { day, system }.build());
        }
    }
    Ok(())
}

// 观测按北京时间自然日汇总。
const BEIJING: Duration = Duration::hours(8);
fn local_day(at: UtcDateTime) -> Result<String, ReportError> {
    Ok(at
        .checked_add(BEIJING)
        .context(report_error::DateOverflow2)?
        .date()
        .to_string())
}

enum Record {
    Uploads { bytes: u128, complete: bool },
    Inventory { bytes: u128, complete: bool },
    Observation(Observation),
}

struct Row {
    at: UtcDateTime,
    run: RunId,
    attempt: RunAttempt,
    record: Record,
}

#[derive(Serialize)]
struct Daily {
    day: String,
    bytes: u128,
    complete: bool,
}

#[derive(Serialize)]
struct Report {
    start: String,
    end: String,
    reuse: Vec<Reuse>,
    retention: Vec<Simulation>,
    uploads: Vec<Daily>,
    inventory: Vec<Daily>,
    timing: Vec<Sample>,
    issues: Vec<Issue>,
}

fn summarize(
    mut rows: Vec<Row>,
    kind: Kind,
    since: UtcDateTime,
    now: UtcDateTime,
    mut issues: Vec<Issue>,
) -> Result<Report, ReportError> {
    let mut observations = Vec::new();
    let mut uploads = BTreeMap::new();
    let mut inventory = BTreeMap::new();
    let mut groups = Groups::new();
    let mut samples = Samples::default();
    let mut runs = BTreeMap::new();
    rows.sort_by_key(|r| (r.at, r.run, r.attempt));
    for Row {
        at,
        run,
        attempt,
        record,
    } in rows
    {
        if at < since || at > now {
            continue;
        }
        let day = local_day(at).attach()?;
        let next = runs
            .len()
            .checked_add(1)
            .context(report_error::CountOverflow2)?;
        let run = *runs.entry(run).or_insert(next);
        match record {
            Record::Uploads { bytes, complete } => {
                if !complete {
                    issues.push(issue::Uploads2 { value: day.clone() }.build());
                }
                let item = uploads.entry(day.clone()).or_insert(Daily {
                    day,
                    bytes: 0,
                    complete: true,
                });
                item.bytes = item.bytes.checked_add(bytes).ok_or_else(|| {
                    report_error::UploadOverflow2 {
                        day: item.day.clone(),
                    }
                    .build()
                })?;
                item.complete &= complete;
            }
            Record::Inventory { bytes, complete } => {
                if !complete {
                    issues.push(issue::Inventory2 { value: day.clone() }.build());
                }
                inventory.insert(
                    day.clone(),
                    Daily {
                        day,
                        bytes,
                        complete,
                    },
                );
            }
            Record::Observation(obs) => {
                group(
                    &mut groups,
                    &day,
                    &obs,
                    &mut issues,
                    &mut samples,
                    run,
                    attempt,
                )
                .attach()?;
                observations.push((at, obs));
            }
        }
    }
    let retention = match kind {
        Kind::Overview | Kind::Retention => {
            simulate::compare(&observations, &mut issues).attach()?
        }
        Kind::Reuse | Kind::Uploads => Vec::new(),
    };
    let reuse = groups
        .into_iter()
        .map(|((day, platform, purpose), (paths, bytes))| {
            Ok(Reuse {
                day,
                platform,
                purpose,
                paths: paths.try_into().attach()?,
                bytes: bytes.try_into().attach()?,
            })
        })
        .collect::<Result<Vec<_>, ReportError>>()
        .attach()?;
    Ok(Report {
        start: local_day(since).attach()?,
        end: local_day(now).attach()?,
        reuse,
        retention,
        uploads: uploads.into_values().collect(),
        inventory: inventory.into_values().collect(),
        timing: samples.timing,
        issues,
    })
}

fn percent(value: Option<Rate>) -> String {
    value.map_or_else(|| "缺失".to_owned(), |n| format_percent(n.tenths))
}

fn print_rows<T: Serialize>(rows: &[T], label: &str) -> Result<(), BuilderError> {
    for row in rows {
        cli_result!(
            "{label}  {}",
            to_string(row)
                .context(json_error::Encode2)
                .context(builder_error::Json2)?
        );
    }
    Ok(())
}

pub async fn run(args: ReportArgs, ctx: &Inputs) -> Result<(), BuilderError> {
    let now = UtcDateTime::now();
    let days_back = args
        .days
        .checked_sub(1)
        .context(report_error::DateOverflow2)
        .context(builder_error::Report2)?;
    let since = now
        .checked_add(BEIJING)
        .map(|at| at.replace_time(Time::MIDNIGHT))
        .and_then(|at| at.checked_sub(Duration::days(i64::from(days_back))))
        .and_then(|at| at.checked_sub(BEIJING))
        .context(report_error::DateOverflow2)
        .context(builder_error::Report2)?;
    let mut issues = Vec::new();
    let rows = input::actions(&args, since, &mut issues, ctx)
        .await
        .attach()?;
    let mut report =
        summarize(rows, args.kind, since, now, issues).context(builder_error::Report2)?;
    let mut check = |label: &'static str, days: usize| {
        if days < usize::from(args.days) {
            report.issues.push(
                issue::Coverage2 {
                    label,
                    days,
                    expected: args.days,
                }
                .build(),
            );
        }
    };
    if matches!(args.kind, Kind::Overview | Kind::Uploads) {
        check("上传量", report.uploads.len());
        check("存储盘点", report.inventory.len());
    }
    if matches!(args.kind, Kind::Overview | Kind::Reuse | Kind::Retention) {
        check(
            "复用统计",
            report
                .reuse
                .iter()
                .map(|v| &v.day)
                .collect::<BTreeSet<_>>()
                .len(),
        );
    }
    if let Some(path) = args.html {
        let safe = to_string(&report)
            .context(json_error::Encode2)
            .context(builder_error::Json2)?
            .replace('<', "\\u003c");
        fs::write(
            path,
            include_str!("report/dashboard.html").replace("__DATA__", &safe),
        )
        .context(builder_error::Io2)?;
    }
    if args.json {
        cli_result!(
            "{}",
            to_string_pretty(&report)
                .context(json_error::Encode2)
                .context(builder_error::Json2)?
        );
    } else {
        cli_result!("缓存统计  {} 至 {}（北京时间）", report.start, report.end);
        for item in &report.reuse {
            let c = &item.paths;
            let b = &item.bytes;
            cli_result!(
                "{} {} {}  覆盖 {} / {}  私有复用 {} / {}  全部复用 {} / {}（路径数 / NAR 大小）  同轮跨机 {}  重跑 {}",
                item.day,
                to_string(&item.platform)
                    .context(json_error::Encode2)
                    .context(builder_error::Json2)?,
                to_string(&item.purpose)
                    .context(json_error::Encode2)
                    .context(builder_error::Json2)?,
                percent(c.coverage),
                percent(b.coverage),
                percent(c.private),
                percent(b.private),
                percent(c.all),
                percent(b.all),
                c.counts.cross_runner,
                c.counts.rerun
            );
        }
        print_rows(&report.uploads, "上传").attach()?;
        print_rows(&report.inventory, "存储").attach()?;
        print_rows(&report.timing, "平台样本（null 表示未知）").attach()?;
        print_rows(&report.retention, "保留模拟").attach()?;
        for issue in &report.issues {
            public_warning!("警告  {issue}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
