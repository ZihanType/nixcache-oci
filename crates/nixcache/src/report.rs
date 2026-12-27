//! 本地历史查询。只有聚合后的数值能进入终端、JSON 和离线页面。
mod input;
mod simulate;

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::PathBuf,
    result,
};

use clap::{Args, ValueEnum};
use nixcache_core::timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json, to_string, to_string_pretty};
use time::{Duration, UtcDateTime};

use crate::usage::Metrics;

type Result<T> = result::Result<T, Box<dyn Error>>;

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
    #[arg(
        long,
        env = "NIXCACHE_REPORT_REPO",
        default_value = "ZihanType/public-nix-ci"
    )]
    repo: String,
    /// 从加密备份读取本地附件密钥
    #[arg(long)]
    backup: Option<PathBuf>,
    /// 向标准输出写入汇总 JSON
    #[arg(long)]
    json: bool,
    /// 将图表和统计保存在一个离线文件内
    #[arg(long)]
    html: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Observation {
    purpose: String,
    platforms: Vec<Platform>,
    missing: Vec<String>,
    #[serde(rename = "_attempt")]
    attempt: Option<u64>,
}
#[derive(Deserialize)]
struct Platform {
    system: String,
    paths: Vec<Item>,
    attempt: Option<u64>,
    input: Option<String>,
    baseline: Option<String>,
    timing: Option<Timing>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Timing {
    build_ms: Option<u64>,
    finish_ms: Option<u64>,
    upload_bytes: Option<u64>,
    overlap_ms: Option<u64>,
    latency_ms: Vec<u64>,
    unknown: u64,
}
#[derive(Clone, Copy, Deserialize, PartialEq)]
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
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Item {
    id: String,
    role: String,
    bytes: u64,
    source: Source,
    covered: bool,
    archive: Option<String>,
    stored: Option<u64>,
    refs: Vec<String>,
}

#[derive(Default, Serialize)]
struct Counts {
    needed: u64,
    covered: u64,
    added: u64,
    private: u64,
    #[serde(rename = "crossRunner")]
    cross_runner: u64,
    rerun: u64,
    built: u64,
    cached: u64,
    unknown: u64,
    missing: u64,
}
impl Counts {
    fn add(&mut self, item: &Item, n: u64) {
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
                self.cross_runner += n * u64::from(item.source == Source::CrossRunner);
                self.rerun += n * u64::from(item.source == Source::Rerun);
            }
            Source::Built => self.built += n,
            Source::Other => self.cached += n,
            Source::Unknown => self.unknown += n,
        }
        self.added += n;
    }
}

fn ratio(n: u64, d: u64) -> Option<f64> {
    if d == 0 {
        None
    } else {
        Some(100.0 * n as f64 / d as f64)
    }
}
fn rates(c: &Counts) -> Value {
    json!({"counts":c,"coverage":ratio(c.covered,c.needed),"private":ratio(c.private,c.added),"all":ratio(c.cached,c.added)})
}
type Groups = BTreeMap<(String, String, String), (Counts, Counts)>;

#[derive(Default)]
struct Samples {
    inputs: BTreeMap<String, usize>,
    states: BTreeMap<String, usize>,
    timing: Vec<Value>,
}

fn number(map: &mut BTreeMap<String, usize>, key: &Option<String>) -> Option<usize> {
    let next = map.len() + 1;
    Some(*map.entry(key.clone()?).or_insert(next))
}

fn group(
    groups: &mut Groups,
    day: &str,
    obs: &Observation,
    issues: &mut BTreeSet<String>,
    samples: &mut Samples,
    run: usize,
) {
    if !obs.missing.is_empty() {
        issues.insert(format!("{day} 缺少部分平台数据"));
    }
    for platform in &obs.platforms {
        let system = match platform.system.as_str() {
            "x86_64-linux" => "Linux",
            "aarch64-darwin" => "macOS",
            _ => continue,
        };
        // 沿用平台回执仍参加整轮续期模拟，但没有新增一次构建和上传。
        if obs.attempt.is_some() && platform.attempt.is_some() && platform.attempt != obs.attempt {
            continue;
        }
        if let Some(t) = &platform.timing {
            let mut values = t.latency_ms.clone();
            values.sort_unstable();
            let percentile =
                |p: usize| values.get((values.len() * p).div_ceil(100).saturating_sub(1));
            samples.timing.push(json!({"day":day,"platform":system,"purpose":obs.purpose,
                "run":run,"attempt":platform.attempt,"inputGroup":number(&mut samples.inputs,&platform.input),
                "cacheGroup":number(&mut samples.states,&platform.baseline),"buildMs":t.build_ms,
                "finishMs":t.finish_ms,"uploadBytes":t.upload_bytes,"overlapMs":t.overlap_ms,
                "latencyP50Ms":percentile(50),"latencyP99Ms":percentile(99),"known":values.len(),"unknown":t.unknown}));
        } else {
            issues.insert(format!("{day} {system} 缺少构建耗时"));
        }
        let mut seen = BTreeSet::new();
        for p in &platform.paths {
            if p.role == "probe" || !seen.insert(&p.id) {
                continue;
            }
            if p.source == Source::Missing {
                issues.insert(format!("{day} {system} 缺少构建前基线"));
            }
            for purpose in [&obs.purpose[..], "all"] {
                for label in [system, "all"] {
                    let (paths, bytes) = groups
                        .entry((day.to_owned(), label.to_owned(), purpose.to_owned()))
                        .or_default();
                    paths.add(p, 1);
                    bytes.add(p, p.bytes);
                }
            }
        }
    }
}

fn local_day(at: UtcDateTime) -> String {
    (at + Duration::hours(8)).date().to_string()
}

// 公共附件即使被替换，导出也只接受数值和通过解析的时刻。
fn window(raw: &Value) -> Option<Value> {
    let start = timestamp::parse(raw["start"].as_str()?)?;
    let end = timestamp::parse(raw["end"].as_str()?)?;
    let mut data = json!({"start":timestamp::seconds_z(start),"end":timestamp::seconds_z(end),
        "durationMs":raw["durationMs"].as_u64()});
    for scope in ["account", "project"] {
        let metrics = from_value::<Metrics>(raw[scope].clone()).unwrap_or_default();
        data[scope] = json!(metrics);
    }
    Some(data)
}

fn summarize(
    mut rows: Vec<Value>,
    kind: Kind,
    since: UtcDateTime,
    issues: &mut BTreeSet<String>,
) -> Value {
    let mut observations = Vec::new();
    let mut uploads = BTreeMap::<String, (u64, bool)>::new();
    let mut inventory = BTreeMap::<String, (UtcDateTime, u64, bool)>::new();
    let mut groups = Groups::new();
    let mut samples = Samples::default();
    let mut usage = Vec::new();
    let mut runs = BTreeMap::new();
    rows.sort_by_key(|r| r["measuredAt"].as_str().and_then(timestamp::parse));
    for mut row in rows {
        let Some(at) = row["measuredAt"].as_str().and_then(timestamp::parse) else {
            issues.insert("报告缺少有效采集时间".to_owned());
            continue;
        };
        if at < since {
            continue;
        }
        let day = local_day(at);
        let next = runs.len() + 1;
        let run = *runs.entry(row["_run"].as_u64()).or_insert(next);
        if let Some(cf) = row.get("cloudflare") {
            let daily = window(&cf["daily"]);
            let round = window(&cf["round"]);
            if cf["complete"] != true || daily.is_none() {
                issues.insert(format!("{day} Cloudflare 用量不完整"));
            }
            usage.push(
                json!({"day":day,"run":run,"attempt":row["_attempt"].as_u64(),
                "daily":daily,"round":round,"fullRun":window(&cf["run"])}),
            );
        } else if row.get("uploads").is_some() {
            let u = &row["uploads"];
            let Some(bytes) = u["bytes"].as_u64() else {
                issues.insert(format!("{day} 上传量缺失"));
                continue;
            };
            let entry = uploads.entry(day.clone()).or_insert((0, true));
            entry.0 = entry.0.saturating_add(bytes);
            entry.1 &= u["complete"] == true;
            if !entry.1 {
                issues.insert(format!("{day} 上传量仅为下限"));
            }
        } else if row.get("inventory").is_some() {
            let inv = &row["inventory"];
            let Some(bytes) = inv["totalBytes"].as_u64() else {
                issues.insert(format!("{day} 盘点缺失"));
                continue;
            };
            let entry =
                inventory
                    .entry(day.clone())
                    .or_insert((at, bytes, inv["complete"] == true));
            if at > entry.0 {
                *entry = (at, bytes, inv["complete"] == true);
            }
            if !entry.2 {
                issues.insert(format!("{day} 存储盘点不完整"));
            }
        } else if let Ok(obs) = from_value::<Observation>(row.take())
            && matches!(obs.purpose.as_str(), "regular" | "prewarm")
        {
            group(&mut groups, &day, &obs, issues, &mut samples, run);
            observations.push((at, obs));
        } else {
            issues.insert(format!("{day} 观测记录无法解析"));
        }
    }
    let retention = if matches!(kind, Kind::Overview | Kind::Retention) {
        simulate::compare(&mut observations, issues)
    } else {
        Vec::new()
    };
    let reuse=groups.into_iter().map(|((day,platform,purpose),(paths,bytes))|
        json!({"day":day,"platform":platform,"purpose":purpose,"paths":rates(&paths),"bytes":rates(&bytes)})).collect::<Vec<_>>();
    let uploads = uploads
        .into_iter()
        .map(|(day, (bytes, complete))| json!({"day":day,"bytes":bytes,"complete":complete}))
        .collect::<Vec<_>>();
    let inventory = inventory
        .into_iter()
        .map(|(day, (_, bytes, complete))| json!({"day":day,"bytes":bytes,"complete":complete}))
        .collect::<Vec<_>>();
    json!({"reuse":reuse,"retention":retention,"uploads":uploads,"inventory":inventory,"usage":usage,"timing":samples.timing})
}

fn percent(value: &Value) -> String {
    value
        .as_f64()
        .map_or_else(|| "缺失".to_string(), |n| format!("{n:.1}%"))
}

pub async fn run(args: ReportArgs) -> Result<()> {
    let now = UtcDateTime::now();
    let since = UtcDateTime::from_unix_timestamp(
        ((now.unix_timestamp() + 28_800) / 86_400 + 1 - i64::from(args.days)) * 86_400 - 28_800,
    )?;
    let mut warnings = Vec::new();
    let rows = input::actions(&args, since, &mut warnings).await?;
    let mut issues = BTreeSet::from_iter(warnings);
    let mut report = summarize(rows, args.kind, since, &mut issues);
    let mut expected = Vec::new();
    if matches!(args.kind, Kind::Overview | Kind::Uploads) {
        expected.extend([
            ("uploads", "上传量"),
            ("inventory", "存储盘点"),
            ("usage", "Cloudflare 用量"),
        ]);
    }
    if matches!(args.kind, Kind::Overview | Kind::Reuse | Kind::Retention) {
        expected.push(("reuse", "复用统计"));
    }
    for (key, label) in expected {
        let dates = report[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| v["day"].as_str())
            .collect::<BTreeSet<_>>();
        if dates.len() < usize::from(args.days) {
            issues.insert(format!(
                "{label} 覆盖 {} / {} 天，未观测日期不计为零",
                dates.len(),
                args.days
            ));
        }
    }
    report["start"] = json!(local_day(since));
    report["end"] = json!(local_day(now));
    report["issues"] = json!(issues);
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
        println!(
            "缓存统计  {} 至 {}（北京时间）",
            local_day(since),
            local_day(now)
        );
        for item in report["reuse"].as_array().into_iter().flatten() {
            let c = &item["paths"];
            let b = &item["bytes"];
            println!(
                "{} {} {}  覆盖 {} / {}  私有复用 {} / {}  全部复用 {} / {}（路径数 / NAR 大小）  同轮跨机 {}  重跑 {}",
                item["day"],
                item["platform"],
                item["purpose"],
                percent(&c["coverage"]),
                percent(&b["coverage"]),
                percent(&c["private"]),
                percent(&b["private"]),
                percent(&c["all"]),
                percent(&b["all"]),
                c["counts"]["crossRunner"],
                c["counts"]["rerun"]
            );
        }
        for (name, label) in [
            ("uploads", "上传"),
            ("inventory", "存储"),
            ("usage", "Cloudflare 用量"),
            ("timing", "平台样本（null 表示未知）"),
            ("retention", "保留模拟"),
        ] {
            for item in report[name].as_array().into_iter().flatten() {
                println!("{label}  {item}");
            }
        }
        for issue in issues {
            eprintln!("警告  {issue}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::from_str;

    use super::*;
    #[test]
    fn weighted_groups_exclude_probe_and_local_but_keep_unknown() {
        let time = UtcDateTime::now();
        let mut rows = vec![];
        for (purpose, source) in [
            ("regular", "private"),
            ("prewarm", "local"),
            ("regular", "unknown"),
            ("regular", "other"),
        ] {
            let path = json!({"id":"private-path","role":"build","bytes":if source=="private"{10}else{30},"source":source,"covered":true,"refs":[]});
            let mut probe = path.clone();
            probe["role"] = json!("probe");
            rows.push(json!({"measuredAt":timestamp::precise_z(time),"purpose":purpose,"missing":[],"platforms":[
                {"system":"aarch64-darwin","paths":[path,path,probe]}]}));
        }
        let result = summarize(rows, Kind::Reuse, time, &mut BTreeSet::new());
        let all = result["reuse"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["platform"] == "all" && v["purpose"] == "all")
            .unwrap();
        assert_eq!(all["paths"]["counts"]["needed"], 4);
        assert_eq!(all["paths"]["counts"]["added"], 3);
        assert_eq!(all["bytes"]["counts"]["added"], 70);
        assert_eq!(all["paths"]["counts"]["unknown"], 1);
        assert_eq!(all["paths"]["counts"]["cached"], 2);
        assert!(!result.to_string().contains("private-path"));
        assert_eq!(
            local_day(timestamp::parse("2026-11-30T16:01:00Z").unwrap()),
            "2026-12-01"
        );
    }

    #[test]
    fn history_separates_reuse_sources_and_anonymizes_comparable_samples() {
        let now = UtcDateTime::now();
        // 与采集 Action 使用同一份来源和覆盖率样例。
        let mut paths: Vec<Value> = from_str(include_str!("report/reuse-sample.json")).unwrap();
        for (i, path) in paths.iter_mut().enumerate() {
            path["id"] = json!(i.to_string());
            path["bytes"] = json!(10);
            path["role"] = json!("build");
            path["refs"] = json!([]);
        }
        let row = json!({"measuredAt":timestamp::precise_z(now),"purpose":"regular","missing":[],
            "platforms":[{"system":"x86_64-linux","input":"private-input","baseline":"private-state","paths":paths,
            "timing":{"buildMs":1000,"finishMs":300,"uploadBytes":80,"overlapMs":50,"latencyMs":[200],"unknown":1}}]});
        let data = summarize(
            vec![row.clone(), row],
            Kind::Overview,
            now,
            &mut BTreeSet::new(),
        );
        let counts = &data["reuse"][0]["paths"]["counts"];
        assert_eq!(counts["private"], 8);
        assert_eq!(counts["covered"], 4);
        assert_eq!(counts["crossRunner"], 2);
        assert_eq!(counts["rerun"], 2);
        assert_eq!(counts["unknown"], 4);
        assert_eq!(data["timing"][0]["latencyP50Ms"], 200);
        assert_eq!(data["timing"][1]["cacheGroup"], 1);
        assert!(!data.to_string().contains("private-"));
    }
}
