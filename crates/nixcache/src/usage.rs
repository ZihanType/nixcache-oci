//! 仅用分析和数据库元数据只读权限。报告只含数值与受控时间，API 错误正文不能进入日志。
use std::{collections::HashSet, fs, path::Path, time::Duration};

use nixcache_core::timestamp::{parse, seconds_z};
use reqwest::{Client, RequestBuilder, redirect::Policy};
use serde_json::{Value, from_slice, json, to_vec, to_vec_pretty};
use time::{Time, UtcDateTime};

use crate::env::Env;

// Workers Free 与 D1 Free 的 UTC 自然日及存储上限，来源与指标单位见 docs/operations.md。
const REQUESTS: u64 = 100_000;
const ROWS_READ: u64 = 5_000_000;
const ROWS_WRITTEN: u64 = 100_000;
const SINGLE_DB: u64 = 500_000_000;
const ACCOUNT_DB: u64 = 5_000_000_000;
// 一个请求最多占用统计作业十分钟预算的 1/20，给其他时间窗和指标留出时间。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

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

    async fn send(&self, req: RequestBuilder) -> Option<Value> {
        let response = req
            .bearer_auth(&self.token)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        from_slice(&response.bytes().await.ok()?).ok()
    }

    // 免费账户至多十库。清单不完整时仍可保留确切的项目值，但不能用它推算账户占用。
    async fn storage(&self) -> Option<(Option<u64>, Option<u64>)> {
        let url = format!(
            "{}/accounts/{}/d1/database?per_page=100",
            self.api, self.account
        );
        let data = self.send(self.client.get(url)).await?;
        if data["success"] != true {
            return None;
        }
        let rows = data["result"].as_array()?;
        let mut seen = HashSet::new();
        let mut total = Some(0_u64);
        let mut project = None;
        for row in rows {
            let id = row["uuid"].as_str()?;
            if !seen.insert(id) {
                return None;
            }
            let bytes = row["file_size"].as_u64();
            total = total.and_then(|n| n.checked_add(bytes?));
            if self.database.as_deref() == Some(id) {
                project = bytes;
            }
        }
        if data["result_info"]["total_count"].as_u64() != Some(rows.len() as u64) {
            total = None;
        }
        Some((total, project))
    }

    async fn metrics(&self, start: &str, end: &str, project: bool, workers: bool) -> Option<Value> {
        let (dataset, filter, fields) = if workers {
            (
                "workersInvocationsAdaptive",
                "scriptName",
                "sum { requests } quantiles { cpuTimeP50 cpuTimeP99 }",
            )
        } else {
            (
                "d1AnalyticsAdaptiveGroups",
                "databaseId",
                "sum { rowsRead rowsWritten }",
            )
        };
        let mut variables = json!({"accountTag":self.account,"start":start,"end":end});
        let (decl, constraint) = if project {
            let resource = if workers {
                &self.worker
            } else {
                self.database.as_ref()?
            };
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
        let data = self
            .send(
                self.client
                    .post(format!("{}/graphql", self.api))
                    .header("Content-Type", "application/json")
                    .body(to_vec(&json!({"query":query,"variables":variables})).ok()?),
            )
            .await?;
        if !data["errors"].is_null() && !data["errors"].as_array().is_some_and(Vec::is_empty) {
            return None;
        }
        let [account] = data["data"]["viewer"]["accounts"].as_array()?.as_slice() else {
            return None;
        };
        let [row] = account[dataset].as_array()?.as_slice() else {
            return None;
        };
        Some(row.clone())
    }
}

async fn scope(api: Option<&Analytics>, project: bool, start: &str, end: &str) -> Value {
    let (worker, d1) = if let Some(api) = api {
        tokio::join!(
            api.metrics(start, end, project, true),
            api.metrics(start, end, project, false)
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
    json!({"requests":requests,"requestsPercent":percent(requests,REQUESTS),
           "cpuP50Ms":p50,"cpuP99Ms":p99,"rowsRead":read,"rowsReadPercent":percent(read,ROWS_READ),
           "rowsWritten":written,"rowsWrittenPercent":percent(written,ROWS_WRITTEN),"complete":complete})
}

async fn window(api: Option<&Analytics>, start: UtcDateTime, end: UtcDateTime) -> Value {
    let duration = (end - start).whole_milliseconds();
    let (start, end) = (seconds_z(start), seconds_z(end));
    let (account, project) = tokio::join!(
        scope(api, false, &start, &end),
        scope(api, true, &start, &end)
    );
    let complete = account["complete"] == true && project["complete"] == true;
    json!({"start":start,"end":end,"durationMs":duration,"account":account,"project":project,"complete":complete})
}

pub async fn run(output: &Path, since: Option<&str>) -> Result<(), &'static str> {
    let api = Analytics::new();
    let api = api.as_ref();
    let end = UtcDateTime::now();
    let start = UtcDateTime::new(end.date(), Time::MIDNIGHT);
    let mut daily = window(api, start, end).await;
    let (total, project) = match api {
        Some(api) => api.storage().await.unwrap_or_default(),
        None => (None, None),
    };
    for (key, value, limit) in [
        ("account", total, ACCOUNT_DB),
        ("project", project, SINGLE_DB),
    ] {
        daily[key]["storageBytes"] = json!(value);
        daily[key]["storagePercent"] = json!(percent(value, limit));
        if value.is_none() {
            daily[key]["complete"] = json!(false);
            daily["complete"] = json!(false);
        }
    }
    let round = if let Some(at) = since.and_then(parse).filter(|at| *at < end) {
        window(api, at, end).await
    } else {
        Value::Null
    };
    let complete = daily["complete"] == true && (since.is_none() || round["complete"] == true);
    let report = json!({"measuredAt":seconds_z(end),"cloudflare":{"daily":daily,"round":round,"complete":complete}});
    let error = "无法保存 Cloudflare 用量";
    fs::write(output, to_vec_pretty(&report).map_err(|_| error)?).map_err(|_| error)?;
    if complete {
        Ok(())
    } else {
        Err("Cloudflare 用量未完整取得，请核对统计令牌权限、资源绑定和查询时段")
    }
}
