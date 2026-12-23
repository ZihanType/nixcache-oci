//! 查询身份由 cf 管理。只把筛选并汇总后的统计与固定诊断交给报告。
use std::{collections::BTreeMap, io::ErrorKind, process::Stdio, time::Duration};

use nixcache_core::timestamp;
use serde::Deserialize;
use serde_json::{Value, from_slice, json};
use tempfile::tempdir;
use time::UtcDateTime;
use tokio::{process::Command, time::timeout};

pub(super) async fn query(since: UtcDateTime) -> Result<Vec<Value>, &'static str> {
    // Workers Analytics Engine 按采样间隔加权，保留耗时总数以便重算平均值。
    let sql = format!(
        "SELECT formatDateTime(timestamp, '%Y-%m-%d', 'Asia/Shanghai') AS day,
        blob1 AS category, blob2 AS method, blob3 AS source, blob4 AS outcome,
        SUM(_sample_interval) AS requests, SUM(double1 * _sample_interval) AS millis
        FROM nixcache_gateway WHERE timestamp >= toDateTime({})
        GROUP BY day, category, method, source, outcome ORDER BY day LIMIT 10000 FORMAT JSON",
        since.unix_timestamp()
    );
    // 避免用户当前项目的 .env 或 Cloudflare 配置改变查询身份。
    let dir = tempdir().map_err(|_| "网关统计不可用，无法创建 cf 的临时工作目录")?;
    let mut cmd = Command::new("cf");
    cmd.current_dir(dir.path())
        .env("PWD", dir.path())
        .env("CI", "true")
        .args(["analytics-engine", "sql", "query", "--body", &sql]);
    // 沿用网关查询的 30 秒时限，避免登录或网络故障阻塞整个总览。
    execute(&mut cmd, Duration::from_secs(30)).await
}

async fn execute(cmd: &mut Command, limit: Duration) -> Result<Vec<Value>, &'static str> {
    let output = timeout(limit, cmd.stdin(Stdio::null()).kill_on_drop(true).output())
        .await
        .map_err(|_| "网关统计查询超时，请检查网络后重试")?
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => "网关统计不可用，未找到 cf，请安装 Cloudflare CLI 并检查 PATH",
            _ => "网关统计不可用，请检查 cf 安装和执行权限",
        })?;
    if !output.status.success() {
        let mut message = output.stderr;
        message.push(b'\n');
        message.extend(output.stdout);
        return Err(diagnose(&String::from_utf8_lossy(&message)));
    }
    parse(&output.stdout)
}

fn diagnose(message: &str) -> &'static str {
    let message = message.to_ascii_lowercase();
    let has = |terms: &[&str]| terms.iter().any(|term| message.contains(term));
    if has(&[
        "token expired",
        "expired token",
        "expired or revoked",
        "token has expired",
        "invalid_grant",
        "refresh token",
        "session expired",
        "invalid access token",
        "401 unauthorized",
    ]) {
        "网关统计认证失效，请检查显式令牌或重新运行 cf auth login"
    } else if has(&[
        "no authentication token",
        "not authenticated",
        "not logged in",
        "no credentials",
        "authentication required",
    ]) {
        "网关统计需要登录，请先运行 cf auth login"
    } else if has(&[
        "multiple accounts",
        "select an account",
        "choose an account",
        "account id is required",
        "cloudflare_account_id",
    ]) {
        "网关统计无法确定账户，请设置 CLOUDFLARE_ACCOUNT_ID"
    } else if has(&[
        "forbidden",
        "permission",
        "access denied",
        "not authorized",
        "http 403",
        "status 403",
        "403 forbidden",
        "code: 10000",
    ]) {
        "网关统计访问被拒绝，请确认当前账户有 Account Analytics Read 权限"
    } else if has(&[
        "unknown table",
        "unknown_table",
        "table not found",
        "dataset not found",
    ]) || (has(&["dataset", "table"])
        && has(&["does not exist", "doesn't exist", "not found"]))
    {
        "网关统计找不到 nixcache_gateway 数据集，请核对账户和 Worker 写入配置"
    } else if has(&[
        "fetch failed",
        "network",
        "timed out",
        "timeout",
        "econn",
        "enotfound",
        "getaddrinfo",
        "no such host",
        "connection refused",
        "connection reset",
        "failed to fetch",
    ]) {
        "网关统计网络请求失败，请检查网络后重试"
    } else {
        "网关统计查询失败，请用 cf auth whoami 核对身份，并确认 cf 支持 analytics-engine sql query"
    }
}

#[derive(Deserialize)]
struct Response {
    data: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    day: String,
    source: String,
    method: String,
    outcome: String,
    category: String,
    requests: Value,
    millis: Value,
}

fn parse(bytes: &[u8]) -> Result<Vec<Value>, &'static str> {
    from_slice::<Response>(bytes)
        .ok()
        .and_then(|response| aggregate(response.data))
        .ok_or("网关统计响应格式无效，请检查 cf 版本和数据集")
}

// Analytics Engine 的整型聚合值可能编码成 JSON 字符串。
fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite() && *n >= 0.)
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

fn aggregate(rows: Vec<Row>) -> Option<Vec<Value>> {
    let mut days = BTreeMap::<String, Gateway>::new();
    for row in rows {
        timestamp::parse(&format!("{}T00:00:00Z", row.day))?;
        // 每组至少有一条记录，采样间隔加权后请求数仍为正整数。
        let requests = number(&row.requests).filter(|n| *n >= 1. && n.fract() == 0.)?;
        let stats = days.entry(row.day).or_default();
        stats.requests += requests;
        stats.millis += number(&row.millis)?;
        if !stats.requests.is_finite() || !stats.millis.is_finite() {
            return None;
        }
        match row.source.as_str() {
            "private" => stats.private += requests,
            "official" => stats.official += requests,
            _ => (),
        }
        match row.outcome.as_str() {
            "error" => stats.errors += requests,
            "redirect" => stats.redirects += requests,
            "miss" => stats.misses += requests,
            _ => (),
        }
        match row.category.as_str() {
            "metadata" => stats.metadata += requests,
            "archive" => stats.archives += requests,
            _ => (),
        }
        if row.method == "HEAD" {
            stats.head += requests;
        }
    }
    Some(
        days.into_iter()
            .map(|(day, s)| {
                json!({
                    "day":day,"requests":s.requests,"meanMs":s.millis/s.requests,
                    "private":s.private,"official":s.official,"errorRate":s.errors/s.requests*100.,
                    "redirect":s.redirects,"miss":s.misses,"metadata":s.metadata,
                    "archives":s.archives,"head":s.head
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_recomputes_latency_and_never_counts_redirects_as_downloads() {
        let rows = parse(br#"{"data":[
            {"day":"2026-12-23","requests":"3","millis":6,"method":"GET","category":"archive","source":"private","outcome":"redirect"},
            {"day":"2026-12-23","requests":1,"millis":10,"source":"none","category":"metadata","method":"HEAD","outcome":"error"}
        ]}"#).unwrap();
        assert_eq!(rows[0]["meanMs"], 4.0);
        assert_eq!(rows[0]["errorRate"], 25.0);
        assert_eq!(rows[0]["redirect"], 3.0);
        assert_eq!(rows[0]["archives"], 3.0);
        assert_eq!(rows[0]["head"], 1.0);
        assert_eq!(rows[0]["metadata"], 1.0);
    }

    #[test]
    fn diagnostics_only_expose_fixed_remedies() {
        for (error, hint) in [
            ("No authentication token found", "cf auth login"),
            ("OAuth token has expired", "认证失效"),
            ("Multiple accounts found", "CLOUDFLARE_ACCOUNT_ID"),
            ("HTTP 403 Forbidden", "Account Analytics Read"),
            ("Table nixcache_gateway does not exist", "数据集"),
            ("fetch failed", "网络"),
            ("unexpected failure", "cf auth whoami"),
        ] {
            let message = diagnose(&format!("{error} private-marker"));
            assert!(message.contains(hint));
            assert!(!message.contains("private-marker"));
        }
    }

    #[tokio::test]
    async fn slow_query_is_cancelled() {
        let mut cmd = Command::new("sleep");
        cmd.arg("10");
        let error = execute(&mut cmd, Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(error.contains("超时"));
    }
}
