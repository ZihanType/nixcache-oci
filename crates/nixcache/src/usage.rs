//! 仅用账户分析只读权限。报告只含数值与受控时间，API 错误正文不能进入日志。
use std::{collections::BTreeMap, fs, path::Path, time::Duration};

use nixcache_core::timestamp::{parse, seconds_z};
use reqwest::{Client, redirect::Policy};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, Error},
};
use serde_json::{Value, from_slice, from_value, json, to_vec, to_vec_pretty};
use time::{Duration as Span, Time, UtcDateTime};

use crate::{device::valid_database, env::Env};

// Workers Free 与 D1 Free 的 UTC 自然日及存储上限，来源与指标单位见 docs/operations.md。
const REQUESTS: u64 = 100_000;
const ROWS_READ: u64 = 5_000_000;
const ROWS_WRITTEN: u64 = 100_000;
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

#[derive(Default, Serialize, Deserialize)]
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
    rows_read: Option<u64>,
    #[serde(deserialize_with = "metric")]
    rows_read_percent: Option<f64>,
    #[serde(deserialize_with = "metric")]
    rows_written: Option<u64>,
    #[serde(deserialize_with = "metric")]
    rows_written_percent: Option<f64>,
    #[serde(deserialize_with = "metric")]
    storage_sample: Option<StorageSample>,
}

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize)]
struct Usage {
    #[serde(flatten)]
    metrics: Metrics,
    complete: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    start: String,
    end: String,
    duration_ms: i128,
    account: Usage,
    project: Usage,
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
                "sum { requests } quantiles { cpuTimeP50 cpuTimeP99 }",
                Some(&self.worker),
            ),
            Dataset::D1 => (
                "d1AnalyticsAdaptiveGroups",
                "databaseId",
                "sum { rowsRead rowsWritten }",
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
        && read.is_some()
        && written.is_some()
        && (requests == Some(0) || (p50.is_some() && p99.is_some()));
    Usage {
        metrics: Metrics {
            requests,
            requests_percent: percent(requests, REQUESTS),
            cpu_p50_ms: p50,
            cpu_p99_ms: p99,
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
        complete: account.complete && project.complete,
        account,
        project,
    }
}

pub async fn run(output: &Path, since: Option<&str>) -> Result<(), &'static str> {
    let api = Analytics::new();
    let api = api.as_ref();
    let end = UtcDateTime::now();
    let start = UtcDateTime::new(end.date(), Time::MIDNIGHT);
    let mut daily = window(api, start, end).await;
    let (total, project) = match api {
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
    let round = if let Some(at) = since.and_then(parse).filter(|at| *at < end) {
        Some(window(api, at, end).await)
    } else {
        None
    };
    let complete =
        daily.complete && (since.is_none() || round.as_ref().is_some_and(|w| w.complete));
    let report = json!({"measuredAt":seconds_z(end),"cloudflare":{"daily":daily,"round":round,"complete":complete}});
    let error = "无法保存 Cloudflare 用量";
    fs::write(output, to_vec_pretty(&report).map_err(|_| error)?).map_err(|_| error)?;
    if complete {
        Ok(())
    } else {
        Err("Cloudflare 用量未完整取得，请核对统计令牌权限、资源绑定和查询时段")
    }
}
