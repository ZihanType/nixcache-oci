//! 唯一建包入口。未知版本、权限不明和损坏数据均不得触发重置。
use std::{collections::HashSet, time::Duration};

use nixcache_core::{CacheIndexRoot, UploadLedger};
use nixcache_ghcr::{RegistryCredentials, UPLOAD_LEDGER_TAG, create_tokio_reqwest_client};
use time::UtcDateTime;
use tokio::time::sleep;

use crate::{
    error::BuilderError,
    options::DEFAULT_BASELINE_TAG as BASELINE_TAG,
    retention::{committed_root, invalid, private_required},
};

// v9 格式的无内容标记，识别建包中断后可继续的空包。
const MARKER: &str = "nixcache-empty-v9";
// GHCR 新建的包及版本可能稍后才在 Packages API 可见。立即查询一次，再指数退避。
const VISIBILITY_DELAYS_SECS: [u64; 4] = [0, 1, 2, 4];

// GitHub 对不存在或无权读取的包都可能返回 404，不能将其误报为公开包。
fn check_init_visibility(
    repo: &str,
    visibility: Option<&str>,
    require_private: bool,
) -> Result<(), BuilderError> {
    match visibility {
        Some("private") => Ok(()),
        Some("public" | "internal") if !require_private => Ok(()),
        Some("public") => Err(BuilderError::InitPackagePublic { repo: repo.into() }),
        Some("internal") => Err(BuilderError::InitPackageInternal { repo: repo.into() }),
        _ => Err(BuilderError::InitVisibilityUnavailable { repo: repo.into() }),
    }
}

pub async fn initialize_cache(
    registry: &str,
    repo: &str,
    credentials: RegistryCredentials,
) -> Result<(), BuilderError> {
    let private = private_required()?;
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
    let indexes = oci.indexes();
    let manifests = oci.manifests();
    let api = oci.github()?;
    let exists = manifests.head(BASELINE_TAG).await?.is_some();
    let mut visibility = api.visibility().await?;
    if visibility.is_none() && !exists {
        // 空清单不含用户内容，只在缺少包时写入，避免私有数据早于权限检查。
        if manifests.head(MARKER).await?.is_none() {
            indexes.write_initial_marker(MARKER).await?;
        }
        for delay in VISIBILITY_DELAYS_SECS {
            sleep(Duration::from_secs(delay)).await;
            visibility = api.visibility().await?;
            if visibility.is_some() {
                break;
            }
        }
    }
    check_init_visibility(repo, visibility.as_deref(), private)?;
    if committed_root(&oci).await?.is_some() {
        println!("缓存包 {repo}/nix-cache 已初始化，沿用现有索引和账本。");
        return Ok(());
    }
    if exists {
        return Err(invalid("production index disappeared"));
    }
    // 保留中断后已经上传的空账本。通过清单摘要核实所有历史版本，禁止混用旧包。
    let mut marker = indexes.get_image_manifest(MARKER).await?;
    if marker.is_none() {
        if api
            .version_page(1)
            .await?
            .is_none_or(|rows| !rows.is_empty())
        {
            return Err(invalid("existing versions without a global index"));
        }
        indexes.write_initial_marker(MARKER).await?;
        marker = indexes.get_image_manifest(MARKER).await?;
    }
    let (marker, marker_digest) = marker.ok_or_else(|| invalid("missing initialization marker"))?;
    if !indexes.is_initial_marker(&marker) {
        return Err(invalid("unexpected initialization marker"));
    }
    let staged = indexes.get_image_manifest(UPLOAD_LEDGER_TAG).await?;
    let mut allowed = HashSet::from([marker_digest]);
    if let Some((_, digest)) = &staged {
        allowed.insert(digest.clone());
    }
    let mut verified = false;
    for delay in VISIBILITY_DELAYS_SECS {
        sleep(Duration::from_secs(delay)).await;
        let versions = api
            .version_page(1)
            .await?
            .ok_or_else(|| invalid("cannot verify empty package"))?;
        if versions.iter().any(|v| !allowed.contains(&v.name)) {
            return Err(invalid("package is not empty"));
        }
        if versions
            .into_iter()
            .map(|row| row.name)
            .collect::<HashSet<_>>()
            == allowed
        {
            verified = true;
            break;
        }
    }
    if !verified {
        return Err(invalid("initialization versions are incomplete"));
    }
    let ledger_digest = if let Some((_, digest)) = staged {
        let ledger = oci.retention().read_ledger_digest(&digest).await?;
        if !ledger.nars.is_empty() || !ledger.uploads.is_empty() || !ledger.retired_paths.is_empty()
        {
            return Err(invalid("refusing to reset existing ledger"));
        }
        digest
    } else {
        oci.retention()
            .write_ledger(&UploadLedger::new(
                oci.repo().into(),
                oci.authority().into(),
                UtcDateTime::now(),
            ))
            .await?
    };
    if manifests.head(BASELINE_TAG).await?.is_some() {
        return Err(invalid("concurrent initialization"));
    }
    let root = CacheIndexRoot::new(oci.repo(), oci.authority());
    indexes.commit(BASELINE_TAG, &root, &ledger_digest).await?;
    println!("已初始化缓存包 {repo}/nix-cache。");
    Ok(())
}
