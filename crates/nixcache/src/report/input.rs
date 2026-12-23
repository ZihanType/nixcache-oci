//! 只下载报告，忽略构建回执、诊断和发布凭据。重跑的上传报告已跨尝试累计。
use std::{collections::BTreeMap, fs, time::Duration};

use futures_util::{StreamExt, stream};
use nixcache_core::timestamp;
use reqwest::{Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, from_slice};
use tempfile::tempdir;
use time::UtcDateTime;
use tokio::process::Command;

use super::{Kind, ReportArgs, Result};
use crate::{
    artifact::{Purpose, ReportKey},
    env::Env,
};

#[derive(Deserialize)]
struct Run {
    id: u64,
}
#[derive(Deserialize)]
struct Attachment {
    name: String,
    created_at: String,
    expired: bool,
    workflow_run: Option<Run>,
}
#[derive(Deserialize)]
struct Page {
    artifacts: Vec<Attachment>,
}

fn classify(name: &str, kind: Kind) -> Option<(&'static str, u64, Option<Purpose>)> {
    if name == "nixcache-observation"
        && matches!(kind, Kind::Reuse | Kind::Retention | Kind::Overview)
    {
        return Some(("observation.enc", 1, Some(Purpose::Observation)));
    }
    if matches!(kind, Kind::Uploads | Kind::Overview) {
        if let Some(n) = name.strip_prefix("nixcache-upload-report-attempt-") {
            return Some(("upload-report.json", n.parse().ok()?, None));
        }
        if let Some(n) = name.strip_prefix("ghcr-storage-report-attempt-") {
            return Some((
                "ghcr-storage-report.enc",
                n.parse().ok()?,
                Some(Purpose::Inventory),
            ));
        }
    }
    None
}

pub(super) async fn actions(
    args: &ReportArgs,
    since: UtcDateTime,
    issues: &mut Vec<String>,
) -> Result<Vec<Value>> {
    let repo = &args.repo;
    if repo.split('/').count() != 2
        || !repo.split('/').all(|s| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    {
        return Err("无效的 GitHub 仓库名".into());
    }
    let mut selected = BTreeMap::new();
    for page in 1.. {
        let output = Command::new("gh")
            .args([
                "api",
                &format!("repos/{repo}/actions/artifacts?per_page=100&page={page}"),
            ])
            .output()
            .await?;
        if !output.status.success() {
            issues.push("无法列出部分 GitHub Actions 附件，请检查 gh 登录和读取权限".into());
            break;
        }
        let items = from_slice::<Page>(&output.stdout)?.artifacts;
        let mut done = items.len() < 100;
        for item in items {
            if timestamp::parse(&item.created_at).is_some_and(|at| at < since) {
                done = true;
                continue;
            }
            let Some((file, attempt, purpose)) = classify(&item.name, args.kind) else {
                continue;
            };
            let Some(run) = item.workflow_run else {
                continue;
            };
            if item.expired {
                continue;
            }
            let slot = selected
                .entry((run.id, file))
                .or_insert((0, String::new(), purpose));
            if attempt > slot.0 {
                *slot = (attempt, item.name, purpose);
            }
        }
        if done {
            break;
        }
    }
    let key = if selected.values().any(|(_, _, purpose)| purpose.is_some()) {
        ReportKey::local(args.backup.as_deref()).ok()
    } else {
        None
    };
    let key = key.as_ref();
    let jobs = stream::iter(selected)
        .map(|((id, file), (_, name, purpose))| async move {
            let dir = tempdir().ok()?;
            let output = Command::new("gh")
                .args([
                    "run",
                    "download",
                    &id.to_string(),
                    "--name",
                    &name,
                    "--repo",
                    repo,
                    "--dir",
                ])
                .arg(dir.path())
                .output()
                .await
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let path = dir.path().join(file);
            if path.is_symlink() {
                return None;
            }
            let bytes = fs::read(path).ok()?;
            if let Some(purpose) = purpose {
                key?.read(bytes, purpose, repo, id).ok()
            } else {
                let value: Value = from_slice(&bytes).ok()?;
                value.get("uploads")?;
                Some(value)
            }
        })
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
    let failed = jobs.iter().filter(|v| v.is_none()).count();
    if failed > 0 {
        issues.push(format!(
            "{failed} 份附件未能下载或解密，请核对本地附件密钥与访问权限"
        ));
    }
    Ok(jobs.into_iter().flatten().collect())
}

pub(super) async fn worker(since: UtcDateTime) -> Result<Vec<Value>> {
    let account = Env::get("CLOUDFLARE_ACCOUNT_ID")
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("缺少账户")?;
    let token = Env::get("CLOUDFLARE_API_TOKEN").ok_or("缺少只读令牌")?;
    // Workers Analytics Engine 按采样间隔加权，保留耗时总数以便重算平均值。
    let sql = format!(
        "SELECT formatDateTime(timestamp, '%Y-%m-%d', 'Asia/Shanghai') AS day,
        blob1 AS category, blob2 AS method, blob3 AS source, blob4 AS outcome,
        SUM(_sample_interval) AS requests, SUM(double1 * _sample_interval) AS millis
        FROM nixcache_gateway WHERE timestamp >= toDateTime({})
        GROUP BY day, category, method, source, outcome ORDER BY day LIMIT 10000 FORMAT JSON",
        since.unix_timestamp()
    );
    let response = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?
        .post(format!(
            "https://api.cloudflare.com/client/v4/accounts/{account}/analytics_engine/sql"
        ))
        .bearer_auth(token)
        .body(sql)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    Ok(response["data"].as_array().ok_or("缺少网关数据")?.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_only_summary_files() {
        assert!(matches!(
            classify("nixcache-observation", Kind::Reuse),
            Some(("observation.enc", 1, Some(Purpose::Observation)))
        ));
        assert_eq!(
            classify("nixcache-upload-report-attempt-4", Kind::Uploads)
                .unwrap()
                .1,
            4
        );
        for name in [
            "nixcache-receipt-x86_64-linux",
            "nixcache-publication",
            "nixcache-plan",
            "nixcache-upload-report-attempt-x",
        ] {
            assert!(classify(name, Kind::Overview).is_none());
        }
    }
}
