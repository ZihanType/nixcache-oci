//! 只下载报告，忽略构建回执、诊断和发布凭据。重跑的上传报告已跨尝试累计。
use std::{collections::BTreeMap, fs};

use futures_util::{StreamExt, stream};
use nixcache_core::json::from_slice;
use nixcache_core::timestamp;
use serde::Deserialize;
use serde_json::Value;
use tempfile::tempdir;
use time::UtcDateTime;
use tokio::process::Command;

use super::{Kind, ReportArgs, Result};
use crate::{
    artifact::{Purpose, ReportKey},
    inputs::Inputs,
    options::args::auth::github,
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
    let attempt = |n: &str| n.parse::<u64>().ok().filter(|&n| n > 0);
    if matches!(kind, Kind::Reuse | Kind::Retention | Kind::Overview)
        && let Some(n) = name.strip_prefix("nixcache-observation-attempt-")
    {
        return Some(("observation.enc", attempt(n)?, Some(Purpose::Observation)));
    }
    if matches!(kind, Kind::Uploads | Kind::Overview) {
        if let Some(n) = name.strip_prefix("nixcache-upload-report-attempt-") {
            return Some(("upload-report.json", attempt(n)?, None));
        }
        if let Some(n) = name.strip_prefix("ghcr-storage-report-attempt-") {
            return Some((
                "ghcr-storage-report.enc",
                attempt(n)?,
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
    ctx: &Inputs,
) -> Result<Vec<Value>> {
    let token = args.auth.resolve_token()?;
    let token = token.as_str();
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
        let output = Command::from(github(token))
            .args([
                "api",
                &format!("repos/{repo}/actions/artifacts?per_page=100&page={page}"),
            ])
            .output()
            .await?;
        if !output.status.success() {
            issues.push("无法列出部分 GitHub Actions 附件，请检查令牌和读取权限".into());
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
            // 只有上传报告已经跨尝试累计。盘点和观测记录分别保留各轮的实际窗口。
            let round = if file == "upload-report.json" {
                0
            } else {
                attempt
            };
            let slot = selected
                .entry((run.id, file, round))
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
        Some(ReportKey::local(ctx, args.backup.as_deref())?)
    } else {
        None
    };
    let key = key.as_ref();
    let jobs = stream::iter(selected)
        .map(|((id, file, _), (attempt, name, purpose))| async move {
            let dir = tempdir().ok()?;
            let output = Command::from(github(token))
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
            let mut value = if let Some(purpose) = purpose {
                key?.read(bytes, purpose, repo, id).ok()?
            } else {
                let value: Value = from_slice(&bytes).ok()?;
                value.get("uploads")?;
                value
            };
            value.as_object_mut()?.insert("_run".into(), id.into());
            value["_attempt"] = attempt.into();
            Some(value)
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_only_summary_files() {
        for name in [
            "nixcache-observation",
            "nixcache-observation-attempt-0",
            "nixcache-observation-attempt-invalid",
        ] {
            assert!(classify(name, Kind::Reuse).is_none());
        }
        assert!(matches!(
            classify("nixcache-observation-attempt-3", Kind::Retention),
            Some(("observation.enc", 3, Some(Purpose::Observation)))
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
