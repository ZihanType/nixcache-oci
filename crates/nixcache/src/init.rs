//! 唯一建包入口。未知版本、权限不明和损坏数据均不得触发重置。
use std::{collections::HashSet, time::Duration};

use nixcache_core::{CacheIndexRoot, UploadLedger};
use nixcache_ghcr::{RegistryCredentials, Visibility, create_tokio_reqwest_client};
use time::UtcDateTime;
use tokio::time::sleep;

use crate::{
    error::BuilderError,
    options::DEFAULT_BASELINE_TAG as BASELINE_TAG,
    retention::{invalid, private_required},
    snapshot::committed_root,
};

// v10 格式的无内容标记，识别建包中断后可继续的空包。
const MARKER: &str = "nixcache-empty-v10";
// GHCR 新建的包及版本可能稍后才在 Packages API 可见。立即查询一次，再指数退避。
const VISIBILITY_DELAYS_SECS: [u64; 4] = [0, 1, 2, 4];

// GitHub 对不存在或无权读取的包都可能返回 404，不能将其误报为公开包。
fn check_init_visibility(
    repo: &str,
    visibility: Option<Visibility>,
    require_private: bool,
) -> Result<(), BuilderError> {
    match visibility {
        Some(Visibility::Private) => Ok(()),
        Some(Visibility::Public | Visibility::Internal) if !require_private => Ok(()),
        Some(Visibility::Public) => Err(BuilderError::InitPackagePublic { repo: repo.into() }),
        Some(Visibility::Internal) => Err(BuilderError::InitPackageInternal { repo: repo.into() }),
        None => Err(BuilderError::InitVisibilityUnavailable { repo: repo.into() }),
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
    check_init_visibility(repo, visibility, private)?;
    if committed_root(&oci).await?.is_some() {
        println!("缓存包 {repo}/nix-cache 已初始化，沿用现有索引和账本。");
        return Ok(());
    }
    if exists {
        return Err(invalid("production index disappeared"));
    }
    // 未提交的账本只是未引用的 blob，空包唯一允许的版本是初始化标记。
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
    let allowed = HashSet::from([marker_digest]);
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
    let ledger = oci
        .retention()
        .write_ledger(&UploadLedger::new(
            oci.repo().into(),
            oci.authority().into(),
            UtcDateTime::now(),
        ))
        .await?;
    if manifests.head(BASELINE_TAG).await?.is_some() {
        return Err(invalid("concurrent initialization"));
    }
    let root = CacheIndexRoot::new(oci.repo(), oci.authority());
    indexes.commit(BASELINE_TAG, &root, &ledger).await?;
    println!("已初始化缓存包 {repo}/nix-cache。");
    Ok(())
}
