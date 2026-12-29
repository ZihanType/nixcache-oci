//! 本地历史查询。只有聚合后的数值能进入终端、JSON 和离线页面。
mod input;
mod simulate;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Display, Formatter},
    fs, io,
    num::NonZeroU64,
    path::PathBuf,
    process::ExitStatus,
    str::FromStr,
};

use clap::{Args, ValueEnum};
use nixcache_core::{NarDigest, RunAttempt, RunId, StoreHash, json::JsonError};
use nixcache_ghcr::{OciError, canonical_repository};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{to_string, to_string_pretty};
use thiserror::Error;
use time::{Duration, UtcDateTime, error::ComponentRange};

use crate::{BuilderError, artifact::ArtifactError, inputs::Inputs, options::AuthTokenArgs};
use simulate::Simulation;

#[derive(Debug, Error)]
pub enum ReportError {
    #[error("需要 SHA-256 十六进制摘要")]
    InvalidHash,
    #[error("无效采集时间")]
    InvalidTime,
    #[error("探针来源与用途不符")]
    ProbeSource,
    #[error("缺少归档摘要或保存大小")]
    ArchiveFields,
    #[error("无法读取报告密钥或认证附件")]
    Artifact(#[from] ArtifactError),
    #[error("读取报告失败")]
    Io(#[from] io::Error),
    #[error("GitHub CLI 退出状态 {0}")]
    Github(ExitStatus),
    #[error("报告文件是符号链接")]
    Symlink,
    #[error("报告格式无效，{0}")]
    Json(#[from] JsonError),
    #[error("观测平台重复")]
    DuplicateSystem,
    #[error("同一平台的同一路径有相互冲突的观测")]
    ConflictingPath(StoreHash),
    #[error("观测尝试编号 {0} 晚于附件尝试编号 {1}")]
    FutureAttempt(RunAttempt, RunAttempt),
    #[error("观测未列出参与平台")]
    NoPlatforms,
    #[error("无法确定报告起始日期")]
    Date(#[from] ComponentRange),
    #[error("{day} 的上传字节总量超过 u128 范围")]
    UploadOverflow { day: String },
}

#[derive(Clone, Debug)]
struct RunRepository(String);

impl FromStr for RunRepository {
    type Err = OciError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        canonical_repository(text).map(Self)
    }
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
    repo: RunRepository,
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

#[derive(Debug, Error)]
enum Issue {
    #[error("第 {page} 页附件清单缺失，{source}")]
    Listing {
        page: usize,
        #[source]
        source: ReportError,
    },
    #[error("{0}缺失，附件无运行编号")]
    MissingRun(&'static str),
    #[error("第 {index} 份{label}缺失，{source}")]
    Attachment {
        index: usize,
        label: &'static str,
        #[source]
        source: ReportError,
    },
    #[error("{0} 缺少部分平台数据")]
    Platform(String),
    #[error("{day} {system} 缺少构建耗时")]
    Timing { day: String, system: System },
    #[error("{day} {system} 缺少构建前基线")]
    Baseline { day: String, system: System },
    #[error("{0} 上传量仅为下限")]
    Uploads(String),
    #[error("{0} 存储盘点不完整")]
    Inventory(String),
    #[error("完整观测不足 14 个自然日，暂不评估保留策略")]
    Insufficient,
    #[error("{label} 覆盖 {days} / {expected} 天，未观测日期不计为零")]
    Coverage {
        label: &'static str,
        days: usize,
        expected: u16,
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
        return Err(ReportError::InvalidHash);
    }
    Ok(hash)
}

impl TryFrom<String> for InputHash {
    type Error = ReportError;
    fn try_from(hash: String) -> Result<Self, Self::Error> {
        check_hash(hash).map(Self)
    }
}
impl TryFrom<String> for BaselineHash {
    type Error = ReportError;
    fn try_from(hash: String) -> Result<Self, Self::Error> {
        check_hash(hash).map(Self)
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
    fn add(&mut self, item: &Item, n: u128) {
        self.needed += n;
        if item.covered {
            self.covered += n;
        }
        match item.source {
            Source::Local | Source::Probe => return,
            Source::Missing => {
                self.missing += n;
                return;
            }
            Source::Private | Source::CrossRunner | Source::Rerun => {
                self.private += n;
                self.cached += n;
                self.cross_runner += n * u128::from(item.source == Source::CrossRunner);
                self.rerun += n * u128::from(item.source == Source::Rerun);
            }
            Source::Built => self.built += n,
            Source::Other => self.cached += n,
            Source::Unknown => self.unknown += n,
        }
        self.added += n;
    }
}

fn ratio(n: u128, d: u128) -> Option<f64> {
    if d == 0 {
        None
    } else {
        Some(100.0 * n as f64 / d as f64)
    }
}
#[derive(Serialize)]
struct Rates {
    coverage: Option<f64>,
    private: Option<f64>,
    all: Option<f64>,
    counts: Counts,
}

impl From<Counts> for Rates {
    fn from(c: Counts) -> Self {
        Self {
            coverage: ratio(c.covered, c.needed),
            private: ratio(c.private, c.added),
            all: ratio(c.cached, c.added),
            counts: c,
        }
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

fn number<T: Ord + Clone>(map: &mut BTreeMap<T, usize>, key: &Option<T>) -> Option<usize> {
    let next = map.len() + 1;
    Some(*map.entry(key.clone()?).or_insert(next))
}

fn group(
    groups: &mut Groups,
    day: &str,
    obs: &Observation,
    issues: &mut Vec<Issue>,
    samples: &mut Samples,
    run: usize,
    attempt: RunAttempt,
) {
    if !obs.missing.is_empty() {
        issues.push(Issue::Platform(day.into()));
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
            let percentile = |p: usize| {
                values
                    .get((values.len() * p).div_ceil(100).saturating_sub(1))
                    .copied()
            };
            samples.timing.push(Sample {
                day: day.into(),
                platform: system,
                purpose: obs.purpose,
                run,
                attempt: platform.attempt,
                input_group: number(&mut samples.inputs, &platform.input),
                cache_group: number(&mut samples.states, &platform.baseline),
                build_ms: t.build_ms,
                finish_ms: t.finish_ms,
                upload_bytes: t.upload_bytes,
                overlap_ms: t.overlap_ms,
                latency_p50_ms: percentile(50),
                latency_p99_ms: percentile(99),
                known: values.len(),
                unknown: t.unknown,
            });
        } else {
            issues.push(Issue::Timing {
                day: day.into(),
                system,
            });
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
                    paths.add(p, 1);
                    bytes.add(p, u128::from(p.bytes.get()));
                }
            }
        }
        if missing {
            issues.push(Issue::Baseline {
                day: day.into(),
                system,
            });
        }
    }
}

// 观测按北京时间自然日汇总。
const BEIJING: Duration = Duration::hours(8);
fn local_day(at: UtcDateTime) -> String {
    (at + BEIJING).date().to_string()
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
        let day = local_day(at);
        let next = runs.len() + 1;
        let run = *runs.entry(run).or_insert(next);
        match record {
            Record::Uploads { bytes, complete } => {
                if !complete {
                    issues.push(Issue::Uploads(day.clone()));
                }
                let item = uploads.entry(day.clone()).or_insert(Daily {
                    day,
                    bytes: 0,
                    complete: true,
                });
                item.bytes =
                    item.bytes
                        .checked_add(bytes)
                        .ok_or_else(|| ReportError::UploadOverflow {
                            day: item.day.clone(),
                        })?;
                item.complete &= complete;
            }
            Record::Inventory { bytes, complete } => {
                if !complete {
                    issues.push(Issue::Inventory(day.clone()));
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
                );
                observations.push((at, obs));
            }
        }
    }
    let retention = match kind {
        Kind::Overview | Kind::Retention => simulate::compare(&observations, &mut issues),
        Kind::Reuse | Kind::Uploads => Vec::new(),
    };
    let reuse = groups
        .into_iter()
        .map(|((day, platform, purpose), (paths, bytes))| Reuse {
            day,
            platform,
            purpose,
            paths: paths.into(),
            bytes: bytes.into(),
        })
        .collect();
    Ok(Report {
        start: local_day(since),
        end: local_day(now),
        reuse,
        retention,
        uploads: uploads.into_values().collect(),
        inventory: inventory.into_values().collect(),
        timing: samples.timing,
        issues,
    })
}

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "缺失".to_owned(), |n| format!("{n:.1}%"))
}

fn print_rows<T: Serialize>(rows: &[T], label: &str) -> Result<(), BuilderError> {
    for row in rows {
        println!("{label}  {}", to_string(row)?);
    }
    Ok(())
}

pub async fn run(args: ReportArgs, ctx: &Inputs) -> Result<(), BuilderError> {
    let now = UtcDateTime::now();
    let day = Duration::DAY.whole_seconds();
    let since = UtcDateTime::from_unix_timestamp(
        ((now + BEIJING).unix_timestamp().div_euclid(day) + 1 - i64::from(args.days)) * day
            - BEIJING.whole_seconds(),
    )
    .map_err(ReportError::Date)?;
    let mut issues = Vec::new();
    let rows = input::actions(&args, since, &mut issues, ctx).await?;
    let mut report = summarize(rows, args.kind, since, now, issues)?;
    let mut check = |label: &'static str, days: usize| {
        if days < usize::from(args.days) {
            report.issues.push(Issue::Coverage {
                label,
                days,
                expected: args.days,
            });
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
        let safe = to_string(&report)?.replace('<', "\\u003c");
        fs::write(
            path,
            include_str!("report/dashboard.html").replace("__DATA__", &safe),
        )?;
    }
    if args.json {
        println!("{}", to_string_pretty(&report)?);
    } else {
        println!("缓存统计  {} 至 {}（北京时间）", report.start, report.end);
        for item in &report.reuse {
            let c = &item.paths;
            let b = &item.bytes;
            println!(
                "{} {} {}  覆盖 {} / {}  私有复用 {} / {}  全部复用 {} / {}（路径数 / NAR 大小）  同轮跨机 {}  重跑 {}",
                item.day,
                to_string(&item.platform)?,
                to_string(&item.purpose)?,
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
        print_rows(&report.uploads, "上传")?;
        print_rows(&report.inventory, "存储")?;
        print_rows(&report.timing, "平台样本（null 表示未知）")?;
        print_rows(&report.retention, "保留模拟")?;
        for issue in &report.issues {
            eprintln!("警告  {issue}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
