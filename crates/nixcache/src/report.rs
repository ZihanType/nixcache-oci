//! 本地历史查询。只有聚合后的数值能进入终端、JSON 和离线页面。
mod input;
mod simulate;

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::PathBuf,
};

use clap::{Args, ValueEnum};
use nixcache_core::timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json, to_string, to_string_pretty};
use time::{Duration, UtcDateTime};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Kind {
    Uploads,
    Reuse,
    Worker,
    Retention,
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
}
#[derive(Deserialize)]
struct Platform {
    system: String,
    paths: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    id: String,
    role: String,
    bytes: u64,
    source: String,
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
        match item.source.as_str() {
            "local" => return,
            "missing" => {
                self.missing += n;
                return;
            }
            "private" => {
                self.private += n;
                self.cached += n;
            }
            "other" => self.cached += n,
            _ => self.unknown += n,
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

fn group(groups: &mut Groups, day: &str, obs: &Observation, issues: &mut BTreeSet<String>) {
    if !obs.missing.is_empty() {
        issues.insert(format!("{day} 缺少部分平台数据"));
    }
    for platform in &obs.platforms {
        let system = match platform.system.as_str() {
            "x86_64-linux" => "Linux",
            "aarch64-darwin" => "macOS",
            _ => continue,
        };
        let mut seen = BTreeSet::new();
        for p in &platform.paths {
            if p.role == "probe" || !seen.insert(&p.id) {
                continue;
            }
            if p.source == "missing" {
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

fn summarize(
    rows: Vec<Value>,
    kind: Kind,
    since: UtcDateTime,
    issues: &mut BTreeSet<String>,
) -> Value {
    let mut observations = Vec::new();
    let mut uploads = BTreeMap::<String, (u64, bool)>::new();
    let mut inventory = BTreeMap::<String, (UtcDateTime, u64, bool)>::new();
    let mut groups = Groups::new();
    for mut row in rows {
        let Some(at) = row["measuredAt"].as_str().and_then(timestamp::parse) else {
            issues.insert("报告缺少有效采集时间".to_owned());
            continue;
        };
        if at < since {
            continue;
        }
        let day = local_day(at);
        if row.get("uploads").is_some() {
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
            group(&mut groups, &day, &obs, issues);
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
    json!({"reuse":reuse,"retention":retention,"uploads":uploads,"inventory":inventory})
}

#[derive(Default)]
struct Gateway {
    requests: f64,
    millis: f64,
    private: f64,
    official: f64,
    errors: f64,
    redirects: f64,
    misses: f64,
    metadata: f64,
    archives: f64,
    head: f64,
}

fn worker_rows(rows: Vec<Value>) -> Vec<Value> {
    let mut days = BTreeMap::<String, Gateway>::new();
    for row in rows {
        let Some(day) = row["day"].as_str() else {
            continue;
        };
        let number = |key: &str| {
            row[key]
                .as_f64()
                .or_else(|| row[key].as_str()?.parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n >= 0.)
        };
        let (Some(requests), Some(ms)) = (number("requests"), number("millis")) else {
            continue;
        };
        let stats = days.entry(day.to_owned()).or_default();
        stats.requests += requests;
        stats.millis += ms;
        match row["source"].as_str() {
            Some("private") => stats.private += requests,
            Some("official") => stats.official += requests,
            _ => (),
        }
        match row["outcome"].as_str() {
            Some("error") => stats.errors += requests,
            Some("redirect") => stats.redirects += requests,
            Some("miss") => stats.misses += requests,
            _ => (),
        }
        match row["category"].as_str() {
            Some("metadata") => stats.metadata += requests,
            Some("archive") => stats.archives += requests,
            _ => (),
        }
        if row["method"] == "HEAD" {
            stats.head += requests;
        }
    }
    days.into_iter()
        .filter(|(_, s)| s.requests > 0.)
        .map(|(day, s)| {
            json!({
                "day":day,"requests":s.requests,"meanMs":s.millis/s.requests,
                "private":s.private,"official":s.official,"errorRate":s.errors*100./s.requests,
                "redirect":s.redirects,"miss":s.misses,"metadata":s.metadata,
                "archives":s.archives,"head":s.head
            })
        })
        .collect()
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
    let rows = if args.kind == Kind::Worker {
        vec![]
    } else {
        input::actions(&args, since, &mut warnings).await?
    };
    let mut issues = BTreeSet::from_iter(warnings);
    let mut report = summarize(rows, args.kind, since, &mut issues);
    let mut expected = Vec::new();
    if matches!(args.kind, Kind::Overview | Kind::Uploads) {
        expected.extend([("uploads", "上传量"), ("inventory", "存储盘点")]);
    }
    if matches!(args.kind, Kind::Overview | Kind::Reuse | Kind::Retention) {
        expected.push(("reuse", "复用统计"));
    }
    if matches!(args.kind, Kind::Overview | Kind::Worker) {
        let rows = match input::worker(since).await {
            Ok(rows) => worker_rows(rows),
            Err(_) => {
                issues.insert("网关统计不可用，请检查 Cloudflare 账户、只读令牌与数据集".into());
                vec![]
            }
        };
        report["worker"] = json!(rows);
        expected.push(("worker", "网关统计"));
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
                "{} {} {}  覆盖 {} / {}  私有复用 {} / {}  全部复用 {} / {}（路径数 / NAR 大小）",
                item["day"],
                item["platform"],
                item["purpose"],
                percent(&c["coverage"]),
                percent(&b["coverage"]),
                percent(&c["private"]),
                percent(&b["private"]),
                percent(&c["all"]),
                percent(&b["all"])
            );
        }
        for (name, label) in [
            ("uploads", "上传"),
            ("inventory", "存储"),
            ("retention", "保留模拟"),
            ("worker", "网关"),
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
    fn worker_recomputes_latency_and_never_counts_redirects_as_downloads() {
        let rows = worker_rows(vec![
            json!({"day":"2026-12-23","requests":"3","millis":6,"category":"archive","source":"private","outcome":"redirect"}),
            json!({"day":"2026-12-23","requests":1,"millis":10,"category":"metadata","method":"HEAD","outcome":"error"}),
        ]);
        assert_eq!(rows[0]["meanMs"], 4.0);
        assert_eq!(rows[0]["errorRate"], 25.0);
        assert_eq!(rows[0]["redirect"], 3.0);
        assert_eq!(rows[0]["archives"], 3.0);
        assert_eq!(rows[0]["head"], 1.0);
        assert_eq!(rows[0]["metadata"], 1.0);
    }
}
