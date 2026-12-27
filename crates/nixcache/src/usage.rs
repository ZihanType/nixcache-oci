//! 分析只读和可选的独立账单只读。只报告受控分组、数值和时刻，API 错误正文不能进入日志。
use std::{collections::BTreeMap, fs, num::NonZeroU64, path::PathBuf, time::Duration};

use clap::Args;
use nixcache_core::timestamp::{parse, seconds_z};
use reqwest::{Client, redirect::Policy};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, Error},
};
use serde_json::{Value, from_slice, from_value, json, to_vec, to_vec_pretty};
use tempfile::tempdir;
use time::{Duration as Span, Time, UtcDateTime};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

use crate::{device::valid_database, env::Env};

// Workers Free 与 D1 Free 的 UTC 自然日及存储上限，来源与指标单位见 docs/operations.md。
const REQUESTS: u64 = 100_000;
const ROWS_READ: u64 = 5_000_000;
const ROWS_WRITTEN: u64 = 100_000;
const OBSERVABILITY: u64 = 500_000_000;
const SINGLE_DB: u64 = 500_000_000;
const ACCOUNT_DB: u64 = 5_000_000_000;
// 统计账户的 D1 存储数据集 maxPageSize，见 docs/operations.md。
const STORAGE_LIMIT: usize = 10_000;
// 一个请求最多占用统计作业十分钟预算的 1/20，给其他时间窗和指标留出时间。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Scope {
    Account,
    Project,
}

enum Dataset {
    Workers,
    D1,
}

// 历史附件逐项校验，只保留白名单中的数值和规范化时间。单项格式错误不会抹掉同窗口其他实测结果。
fn metric<'de, T: DeserializeOwned, D: Deserializer<'de>>(input: D) -> Result<Option<T>, D::Error> {
    Ok(from_value(Value::deserialize(input)?).ok())
}

fn sample_time<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    parse(&String::deserialize(input)?)
        .map(seconds_z)
        .ok_or_else(|| D::Error::custom("无效的 D1 采样时刻"))
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Metrics {
    #[serde(deserialize_with = "metric")]
    requests: Option<u64>,
    #[serde(deserialize_with = "metric")]
    requests_percent: Option<f64>,
    #[serde(deserialize_with = "metric")]
    cpu_p50_ms: Option<f64>,
    #[serde(deserialize_with = "metric")]
    cpu_p99_ms: Option<f64>,
    #[serde(deserialize_with = "metric")]
    worker_sample_interval: Option<f64>,
    #[serde(deserialize_with = "metric")]
    d1_sample_interval: Option<f64>,
    #[serde(deserialize_with = "metric")]
    read_queries: Option<u64>,
    #[serde(deserialize_with = "metric")]
    write_queries: Option<u64>,
    #[serde(deserialize_with = "metric")]
    queries: Option<u64>,
    #[serde(deserialize_with = "metric")]
    rows_read: Option<u64>,
    #[serde(deserialize_with = "metric")]
    rows_read_percent: Option<f64>,
    #[serde(deserialize_with = "metric")]
    rows_written: Option<u64>,
    #[serde(deserialize_with = "metric")]
    rows_written_percent: Option<f64>,
    #[serde(deserialize_with = "metric")]
    storage_sample: Option<StorageSample>,
    #[serde(deserialize_with = "metric")]
    ingestion_bytes: Option<u64>,
    #[serde(deserialize_with = "metric")]
    ingestion_percent: Option<f64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StorageSample {
    bytes: u64,
    percent: f64,
    databases: usize,
    #[serde(deserialize_with = "sample_time")]
    earliest: String,
    #[serde(deserialize_with = "sample_time")]
    latest: String,
}

fn summarize_storage(
    samples: impl Iterator<Item = (UtcDateTime, u64)>,
    limit: u64,
) -> Option<StorageSample> {
    let mut samples = samples.peekable();
    let (mut earliest, _) = *samples.peek()?;
    let mut latest = earliest;
    let mut bytes = 0_u64;
    let mut databases = 0;
    for (at, size) in samples {
        earliest = earliest.min(at);
        latest = latest.max(at);
        bytes = bytes.checked_add(size)?;
        databases += 1;
    }
    Some(StorageSample {
        bytes,
        percent: percent(Some(bytes), limit)?,
        databases,
        earliest: seconds_z(earliest),
        latest: seconds_z(latest),
    })
}

#[derive(Clone, Serialize)]
struct Usage {
    #[serde(flatten)]
    metrics: Metrics,
    complete: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    start: String,
    end: String,
    duration_ms: i128,
    account: Usage,
    project: Usage,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    slices: Vec<Window>,
    complete: bool,
}

struct Analytics {
    client: Client,
    api: String,
    token: String,
    account: String,
    database: Option<String>,
    worker: String,
}

fn percent(value: Option<u64>, limit: u64) -> Option<f64> {
    value.map(|v| v as f64 * 100.0 / limit as f64)
}

impl Analytics {
    fn new() -> Option<Self> {
        let account = Env::get("CLOUDFLARE_ACCOUNT_ID")?;
        if account.len() != 32 || !account.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        #[cfg(feature = "test-ghcr")]
        let api = format!(
            "http://127.0.0.1:{}",
            Env::parse::<u16, _>("NIXCACHE_TEST_CF_PORT")?
        );
        #[cfg(not(feature = "test-ghcr"))]
        let api = "https://api.cloudflare.com/client/v4".to_owned();
        Some(Self {
            client: Client::builder()
                .redirect(Policy::none())
                .timeout(REQUEST_TIMEOUT)
                .build()
                .ok()?,
            token: Env::get("NIXCACHE_ANALYTICS_TOKEN")?,
            database: Env::get("NIXCACHE_D1_ID"),
            worker: Env::get("NIXCACHE_WORKER_NAME").unwrap_or_else(|| "nixcache-metadata".into()),
            account,
            api,
        })
    }

    async fn graphql(&self, query: &str, variables: Value) -> Option<Value> {
        let response = self
            .client
            .post(format!("{}/graphql", self.api))
            .header("Content-Type", "application/json")
            .body(to_vec(&json!({"query":query,"variables":variables})).ok()?)
            .bearer_auth(&self.token)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let mut data: Value = from_slice(&response.bytes().await.ok()?).ok()?;
        if !data["errors"].is_null() && !data["errors"].as_array().is_some_and(Vec::is_empty) {
            return None;
        }
        let [account] = data
            .pointer_mut("/data/viewer/accounts")?
            .as_array_mut()?
            .as_mut_slice()
        else {
            return None;
        };
        Some(account.take())
    }

    async fn storage(&self, end: &str) -> Option<(Option<StorageSample>, Option<StorageSample>)> {
        // 滚动一天，在 UTC 零点后也可看到昨日的最近样本。按原始时刻分组，避免把峰值当成最新值。
        let end = parse(end)?;
        let start = end - Span::DAY;
        let query = format!("query Storage($accountTag: string!, $start: Time!, $end: Time!) {{
            viewer {{ accounts(filter: {{accountTag: $accountTag}}) {{
                d1StorageAdaptiveGroups(limit: {STORAGE_LIMIT}, orderBy: [datetime_DESC, databaseId_ASC],
                    filter: {{datetime_geq: $start, datetime_lt: $end}}) {{
                    dimensions {{ databaseId datetime }}
                    max {{ databaseSizeBytes }}
                }}
            }} }}
        }}");
        let variables =
            json!({"accountTag":self.account,"start":seconds_z(start),"end":seconds_z(end)});
        let account = self.graphql(&query, variables).await?;
        let rows = account["d1StorageAdaptiveGroups"].as_array()?;
        // 满页不能排除漏库。相同库和时刻必须得到一致的大小，不能用旧值掩盖缺失。
        if rows.len() >= STORAGE_LIMIT {
            return None;
        }
        let mut samples = BTreeMap::new();
        for row in rows {
            let dimensions = &row["dimensions"];
            let id = dimensions["databaseId"].as_str()?;
            let at = parse(dimensions["datetime"].as_str()?)?;
            let bytes = row["max"]["databaseSizeBytes"].as_u64()?;
            if !valid_database(id) || !(start..end).contains(&at) {
                return None;
            }
            let history = samples
                .entry(id.to_ascii_lowercase())
                .or_insert_with(BTreeMap::new);
            if history.insert(at, bytes).is_some_and(|prev| prev != bytes) {
                return None;
            }
        }
        let id = self.database.as_ref()?.to_ascii_lowercase();
        let (&at, &size) = samples.get(&id)?.last_key_value()?;
        let project = summarize_storage([(at, size)].into_iter(), SINGLE_DB);
        let latest = samples
            .into_values()
            .filter_map(|mut history| history.pop_last());
        let total = summarize_storage(latest, ACCOUNT_DB);
        Some((total, project))
    }

    async fn metrics(
        &self,
        start: &str,
        end: &str,
        scope: Scope,
        dataset: Dataset,
    ) -> Option<Value> {
        let (dataset, filter, fields, resource) = match dataset {
            Dataset::Workers => (
                "workersInvocationsAdaptive",
                "scriptName",
                "avg { sampleInterval } sum { requests } quantiles { cpuTimeP50 cpuTimeP99 }",
                Some(&self.worker),
            ),
            Dataset::D1 => (
                "d1AnalyticsAdaptiveGroups",
                "databaseId",
                "avg { sampleInterval } sum { readQueries writeQueries rowsRead rowsWritten }",
                self.database.as_ref(),
            ),
        };
        let mut variables = json!({"accountTag":self.account,"start":start,"end":end});
        let (decl, constraint) = if matches!(scope, Scope::Project) {
            let resource = resource?;
            variables["resource"] = json!(resource);
            (", $resource: string!", format!(", {filter}: $resource"))
        } else {
            ("", String::new())
        };
        // 不按资源分组，直接查询账户分位数。不能把各个项目的 P99 求平均。
        let query = format!("query Usage($accountTag: string!, $start: Time!, $end: Time!{decl}) {{
            viewer {{ accounts(filter: {{accountTag: $accountTag}}) {{
                {dataset}(limit:1, filter:{{datetime_geq: $start, datetime_lt: $end{constraint}}}) {{ {fields} }}
            }} }}
        }}");
        let account = self.graphql(&query, variables).await?;
        let [row] = account[dataset].as_array()?.as_slice() else {
            return None;
        };
        Some(row.clone())
    }
}

// 仅独立验收启用。FOCUS v2 按账户和 UTC 日返回总用量，含套餐内部分。
// 资源目录里必须先核实共享摄入指标。绝不使用净计费量、采样事件数或月度累计。
async fn ingestion(account: &str, start: UtcDateTime, end: UtcDateTime) -> Option<u64> {
    if end - start != Span::DAY {
        return None;
    }
    let id = Env::get("NIXCACHE_INGESTION_METRIC")?;
    let dir = tempdir().ok()?;
    let mut cf = Command::new("cf");
    cf.env_clear()
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("PATH", Env::get("PATH")?)
        .env("CI", "true")
        .env("CF_SEND_TELEMETRY", "false")
        .env("CLOUDFLARE_ACCOUNT_ID", account)
        .env("CLOUDFLARE_API_TOKEN", Env::get("NIXCACHE_BILLING_TOKEN")?)
        .args([
            "billing",
            "usage",
            "get-account-usage-v2",
            "--from",
            &start.date().to_string(),
            "--to",
            &end.date().to_string(),
        ])
        .kill_on_drop(true);
    let result = timeout(REQUEST_TIMEOUT, cf.output()).await.ok()?.ok()?;
    if !result.status.success() {
        return None;
    }
    let rows = from_slice::<Vec<Value>>(&result.stdout).ok()?;
    let mut matching = rows.iter().filter(|row| {
        row["BillingAccountId"] == account
            && row["x_BillableMetricId"] == id
            && row["ChargePeriodStart"].as_str().and_then(parse) == Some(start)
    });
    let row = matching.next()?;
    if matching.next().is_some()
        || row["ChargeCategory"] != "Usage"
        || !row["ChargeClass"].is_null()
        || parse(row["ChargePeriodEnd"].as_str()?)? != end
    {
        return None;
    }
    let factor = match row["ConsumedUnit"].as_str()? {
        "B" | "bytes" | "Bytes" => 1.0,
        "GB" => 1_000_000_000.0,
        "MB" => 1_000_000.0,
        _ => return None,
    };
    let bytes = row["ConsumedQuantity"].as_f64()? * factor;
    // 避免浮点乘法误差，拒绝不足一字节精度的数据，且不能溢出公开 JSON 的安全整数。
    ((0.0..2_f64.powi(53)).contains(&bytes)
        && (bytes - bytes.round()).abs() <= f64::EPSILON * bytes)
        .then(|| bytes.round() as u64)
}

async fn scope(api: Option<&Analytics>, scope: Scope, start: &str, end: &str) -> Usage {
    let (worker, d1) = if let Some(api) = api {
        tokio::join!(
            api.metrics(start, end, scope, Dataset::Workers),
            api.metrics(start, end, scope, Dataset::D1)
        )
    } else {
        (None, None)
    };
    let worker = worker.unwrap_or_default();
    let d1 = d1.unwrap_or_default();
    let requests = worker["sum"]["requests"].as_u64();
    let interval = |row: &Value| row["avg"]["sampleInterval"].as_f64().filter(|n| *n >= 1.0);
    let read_queries = d1["sum"]["readQueries"].as_u64();
    let write_queries = d1["sum"]["writeQueries"].as_u64();
    let queries = read_queries
        .zip(write_queries)
        .and_then(|(r, w)| r.checked_add(w));
    let read = d1["sum"]["rowsRead"].as_u64();
    let written = d1["sum"]["rowsWritten"].as_u64();
    let cpu_ms = |key: &str| {
        worker["quantiles"][key]
            .as_f64()
            .filter(|n| *n >= 0.0 && requests != Some(0))
            .map(|n| n / 1000.0)
    };
    let (p50, p99) = (cpu_ms("cpuTimeP50"), cpu_ms("cpuTimeP99"));
    let complete = requests.is_some()
        && queries.is_some()
        && read.is_some()
        && written.is_some()
        && (requests == Some(0) || (p50.is_some() && p99.is_some()));
    Usage {
        metrics: Metrics {
            requests,
            requests_percent: percent(requests, REQUESTS),
            cpu_p50_ms: p50,
            cpu_p99_ms: p99,
            worker_sample_interval: interval(&worker),
            d1_sample_interval: interval(&d1),
            read_queries,
            write_queries,
            queries,
            rows_read: read,
            rows_read_percent: percent(read, ROWS_READ),
            rows_written: written,
            rows_written_percent: percent(written, ROWS_WRITTEN),
            ..Default::default()
        },
        complete,
    }
}

async fn window(api: Option<&Analytics>, start: UtcDateTime, end: UtcDateTime) -> Window {
    let duration_ms = (end - start).whole_milliseconds();
    let (start, end) = (seconds_z(start), seconds_z(end));
    let (account, project) = tokio::join!(
        scope(api, Scope::Account, &start, &end),
        scope(api, Scope::Project, &start, &end)
    );
    Window {
        start,
        end,
        duration_ms,
        slices: Vec::new(),
        complete: account.complete && project.complete,
        account,
        project,
    }
}

#[derive(Debug, Args)]
pub struct UsageArgs {
    #[arg(long)]
    output: PathBuf,
    /// 本次尝试的起点（RFC 3339）
    #[arg(long)]
    since: Option<String>,
    /// 首次尝试的起点（RFC 3339），整次运行独立查询
    #[arg(long)]
    run_since: Option<String>,
    /// 固定截止点，不含该秒。UTC 零点截止时统计上一完整自然日
    #[arg(long)]
    until: Option<String>,
    #[arg(long, env = "GITHUB_RUN_ID")]
    run_id: Option<NonZeroU64>,
    #[arg(long, env = "GITHUB_RUN_ATTEMPT")]
    attempt: Option<NonZeroU64>,
    /// 公开用途，避免在报告中暴露真实脚本名和数据库 UUID
    #[arg(long, env = "NIXCACHE_USAGE_TARGET", default_value = "production", value_parser = ["production", "benchmark", "cold-a", "cold-b"])]
    target: String,
    /// 补齐所涉及的完整 UTC 日，只能用于已经结束的自然日
    #[arg(long, requires = "until")]
    full_days: bool,
    /// 首次保存后等待指定秒数，重新查询原窗口并保留两份结果
    #[arg(long)]
    recheck_after: Option<NonZeroU64>,
}

fn midnight(at: UtcDateTime) -> UtcDateTime {
    UtcDateTime::new(at.date(), Time::MIDNIGHT)
}

// 同次采样共用完全相同的查询。并行平台、尝试和分日窗口只给出各自视图，不相加。
struct Collection<'a> {
    api: Option<&'a Analytics>,
    windows: BTreeMap<(UtcDateTime, UtcDateTime), Window>,
}

impl Collection<'_> {
    async fn daily(&mut self, end: UtcDateTime) -> Window {
        let start = midnight(end - Span::SECOND);
        let mut daily = self.query(start, end).await;
        let (total, project) = match self.api {
            Some(api) => api.storage(&daily.end).await.unwrap_or_default(),
            None => (None, None),
        };
        for (usage, value) in [(&mut daily.account, total), (&mut daily.project, project)] {
            if value.is_none() {
                usage.complete = false;
                daily.complete = false;
            }
            usage.metrics.storage_sample = value;
        }
        if Env::get("NIXCACHE_INGESTION_METRIC").is_some()
            || Env::get("NIXCACHE_BILLING_TOKEN").is_some()
        {
            let bytes = match self.api {
                Some(api) => ingestion(&api.account, start, end).await,
                None => None,
            };
            daily.account.metrics.ingestion_bytes = bytes;
            daily.account.metrics.ingestion_percent = percent(bytes, OBSERVABILITY);
            daily.account.complete &= bytes.is_some();
            daily.complete &= bytes.is_some();
        }
        daily
    }

    async fn query(&mut self, start: UtcDateTime, end: UtcDateTime) -> Window {
        if let Some(w) = self.windows.get(&(start, end)) {
            return w.clone();
        }
        let result = window(self.api, start, end).await;
        self.windows.insert((start, end), result.clone());
        result
    }

    async fn range(&mut self, start: Option<UtcDateTime>, end: UtcDateTime) -> Option<Window> {
        let mut at = start?;
        let mut result = self.query(at, end).await;
        if midnight(at) != midnight(end - Span::SECOND) {
            while at < end {
                let next = (midnight(at) + Span::DAY).min(end);
                let part = self.query(at, next).await;
                result.complete &= part.complete;
                result.slices.push(part);
                at = next;
            }
        }
        Some(result)
    }
}

fn second(at: UtcDateTime) -> UtcDateTime {
    at.replace_nanosecond(0).expect("整秒")
}

async fn collect(api: Option<&Analytics>, args: &UsageArgs, end: UtcDateTime) -> Value {
    let mut data = Collection {
        api,
        windows: BTreeMap::new(),
    };
    let measured = seconds_z(UtcDateTime::now());
    // 限制单次统计在附件的 30 天保留期内，避免配置错误产生无界的分日查询。
    let begin = |s: &str| {
        parse(s)
            .map(second)
            .filter(|at| (end - Span::days(30)..end).contains(at))
    };
    let since = args.since.as_deref().and_then(begin);
    let first = args
        .run_since
        .as_deref()
        .and_then(begin)
        .filter(|at| since.is_none_or(|s| *at <= s));
    let round = data.range(since, end).await;
    let run = data.range(first, end).await;
    let mut days = Vec::new();
    let daily = if args.full_days {
        let mut next = midnight(first.or(since).unwrap_or(end - Span::SECOND)) + Span::DAY;
        while next < end {
            days.push(data.daily(next).await);
            next += Span::DAY;
        }
        let day = data.daily(next).await;
        days.push(day.clone());
        day
    } else {
        data.daily(end).await
    };
    let complete = daily.complete
        && days.iter().all(|day| day.complete)
        && (args.since.is_none() || round.as_ref().is_some_and(|w| w.complete))
        && (args.run_since.is_none() || run.as_ref().is_some_and(|w| w.complete));
    json!({"measuredAt":measured,"source":"Cloudflare GraphQL Analytics","ingestionSource":"Cloudflare FOCUS v2 ConsumedQuantity",
        "target":args.target,"runId":args.run_id,"attempt":args.attempt,
        "daily":daily,"days":days,"round":round,"run":run,"complete":complete})
}

pub async fn run(args: UsageArgs) -> Result<(), &'static str> {
    let api = Analytics::new();
    let now = second(UtcDateTime::now());
    let end = match &args.until {
        None => now,
        Some(s) => parse(s)
            .map(second)
            .filter(|at| *at <= now && at.year() >= 1970)
            .ok_or("用量截止时间无效")?,
    };
    if args.full_days && midnight(end - Span::SECOND) + Span::DAY > now {
        return Err("该 UTC 自然日尚未结束");
    }
    let save = |data: &Value| {
        let error = "无法保存 Cloudflare 用量";
        let report = json!({"measuredAt":data["measuredAt"],"cloudflare":data});
        fs::write(&args.output, to_vec_pretty(&report).map_err(|_| error)?).map_err(|_| error)
    };
    let mut report = collect(api.as_ref(), &args, end).await;
    save(&report)?;
    if let Some(delay) = args.recheck_after {
        sleep(Duration::from_secs(delay.get())).await;
        let initial = report;
        report = collect(api.as_ref(), &args, end).await;
        report["initial"] = initial;
        save(&report)?;
    }
    if report["complete"] == true {
        Ok(())
    } else {
        Err("Cloudflare 用量未完整取得，请核对统计令牌权限、资源绑定和查询时段")
    }
}
