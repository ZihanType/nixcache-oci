//! 只删除旧生产清单版本。共享内容层的生命周期由 GHCR 管理。
use std::{collections::HashSet, time::Duration};

use nixcache_core::timestamp::parse;
use serde_json::from_str;
use time::UtcDateTime;

use super::{
    IndexClient,
    retention::{INDEX_KIND, MANAGED_KIND},
};
use crate::{ContentDigest, GitHubPackageVersion, OciError, OciImageManifest, OciTransport};

pub struct HistoryPlan {
    versions: Vec<(u64, String)>,
    cutoff: UtcDateTime,
    repo: String,
    current: String,
}

impl HistoryPlan {
    pub fn len(&self) -> usize {
        self.versions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.versions.is_empty()
    }
}

fn eligible(v: &GitHubPackageVersion, current: &str, cutoff: UtcDateTime) -> Option<UtcDateTime> {
    // 缺少 tags 不代表无标签，缺少时间也不能推断版本已经过期。
    if v.name == current
        || !v
            .metadata
            .as_ref()?
            .container
            .as_ref()?
            .tags
            .as_ref()?
            .is_empty()
    {
        return None;
    }
    ContentDigest::parse(&v.name).ok()?;
    let created = parse(v.created_at.as_deref()?)?;
    (created < cutoff).then_some(created)
}

fn changed() -> OciError {
    OciError::InvalidDescriptor {
        target: "cache-index".into(),
        details: "cache changed during history collection".into(),
    }
}

impl<T: OciTransport + Clone> IndexClient<'_, T> {
    /// 发布、捕获及维护共用调用方的互斥锁，旧版本按创建时间从早到晚处理。
    pub async fn plan_history(
        &self,
        current: &str,
        cutoff: UtcDateTime,
        limit: usize,
    ) -> Result<HistoryPlan, OciError> {
        let mut rows = self
            .client
            .github()?
            .list_package_versions()
            .await?
            .into_iter()
            .filter_map(|v| eligible(&v, current, cutoff).map(|age| (age, v.id, v.name)))
            .collect::<Vec<_>>();
        rows.sort_unstable();
        let mut versions = Vec::new();
        for (_, id, digest) in rows {
            if versions.len() == limit {
                break;
            }
            let Some((body, _)) = self.client.manifests().get_with_digest(&digest).await? else {
                continue;
            };
            let Ok(manifest) = from_str::<OciImageManifest>(&body) else {
                continue;
            };
            if manifest
                .annotations
                .as_ref()
                .and_then(|a| a.get(MANAGED_KIND))
                .map(String::as_str)
                != Some(INDEX_KIND)
            {
                continue;
            }
            // 即使标记相同也要核实清单、根、账本以及归属。无法证明归属时保留。
            if self.decode_root_manifest(&manifest, &digest).await.is_ok()
                && matches!(
                    self.client.retention().read_ledger(&manifest).await,
                    Ok(Some(_))
                )
            {
                versions.push((id, digest));
            }
        }
        Ok(HistoryPlan {
            versions,
            cutoff,
            repo: self.client.repo().into(),
            current: current.into(),
        })
    }

    pub async fn reclaim_history(
        &self,
        plan: &HistoryPlan,
        limit: usize,
    ) -> Result<usize, OciError> {
        if plan.is_empty() || limit == 0 {
            return Ok(0);
        }
        if plan.repo != self.client.repo() {
            return Err(changed());
        }
        let api = self.client.github()?;
        let versions = api.list_package_versions().await?;
        let current = self
            .client
            .manifests()
            .head("cache-index")
            .await?
            .ok_or_else(changed)?;
        ContentDigest::parse(&current)?;
        let mut deleted = HashSet::new();
        for (id, digest) in &plan.versions {
            if deleted.len() >= limit {
                break;
            }
            let mut matching = versions.iter().filter(|v| v.id == *id || v.name == *digest);
            let Some(v) = matching.next() else { continue };
            if matching.next().is_some()
                || v.id != *id
                || v.name != *digest
                || digest == &plan.current
                || eligible(v, &current, plan.cutoff).is_none()
            {
                continue;
            }
            // 和 NAR 共用删除速率，首项也与上一批隔开。
            self.client.transport().sleep(Duration::from_secs(1)).await;
            api.delete_package_version(*id).await?;
            deleted.insert(*id);
        }
        if !deleted.is_empty()
            && api
                .list_package_versions()
                .await?
                .iter()
                .any(|v| deleted.contains(&v.id))
        {
            return Err(changed());
        }
        Ok(deleted.len())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json};

    use super::*;

    #[test]
    fn requires_known_age_explicitly_untagged_and_not_current() {
        let cutoff = parse("2026-01-04T00:00:00Z").unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        let mut row = json!({"id":1,"name":digest,"created_at":"2026-01-03T23:59:59Z","metadata":{"container":{"tags":[]}}});
        let check = |r, active| eligible(&from_value(r).unwrap(), active, cutoff).is_some();
        assert!(check(row.clone(), "current"));
        assert!(!check(row.clone(), &digest));
        for time in ["2026-01-04T00:00:00Z", "2026-01-05T00:00:00Z", "unknown"] {
            row["created_at"] = json!(time);
            assert!(!check(row.clone(), "current"));
        }
        row["created_at"] = json!("2026-01-01T00:00:00Z");
        for container in [json!({}), json!({"tags":["extra"]}), json!(null)] {
            row["metadata"]["container"] = container;
            assert!(!check(row.clone(), "current"));
        }
    }
}
