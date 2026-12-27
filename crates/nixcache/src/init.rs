//! 唯一建包入口。初始化只允许写入独立的空标记，索引及账本由 D1 管理。
use std::time::Duration;

use nixcache_ghcr::{
    OciClient, OciTransport, RegistryCredentials, Visibility, create_tokio_reqwest_client,
    manifest::INITIAL_MARKER as MARKER,
};
use tokio::time::sleep;

use crate::{error::BuilderError, retention::invalid};

// GHCR 新建的包可能稍后才在 Packages API 可见。立即查询一次，再指数退避。
const VISIBILITY_DELAYS_SECS: [u64; 4] = [0, 1, 2, 4];

fn check_visibility(repo: &str, visibility: Option<Visibility>) -> Result<(), BuilderError> {
    match visibility {
        Some(Visibility::Private) => Ok(()),
        Some(Visibility::Public) => Err(BuilderError::InitPackagePublic { repo: repo.into() }),
        Some(Visibility::Internal) => Err(BuilderError::InitPackageInternal { repo: repo.into() }),
        None => Err(BuilderError::InitVisibilityUnavailable { repo: repo.into() }),
    }
}

/// 每次发布前复核私有性，不能沿用初始化命令或之前任务的结论。
pub async fn check_private_package<T: OciTransport + Clone>(
    oci: &OciClient<T>,
) -> Result<(), BuilderError> {
    check_visibility(oci.repo(), oci.github()?.visibility().await?)?;
    if !oci.manifests().has_initial_marker().await? {
        return Err(invalid(
            "无法核实缓存包初始化标记，请核对目标并运行 nixcache init",
        ));
    }
    check_anonymous(oci).await
}

async fn check_anonymous<T: OciTransport + Clone>(oci: &OciClient<T>) -> Result<(), BuilderError> {
    if !matches!(
        oci.manifests().anonymous_pull_denied(MARKER).await,
        Ok(true)
    ) {
        return Err(invalid("无法确认 GHCR 已拒绝匿名拉取，停止上传"));
    }
    Ok(())
}

pub async fn initialize_cache(
    registry: &str,
    repo: &str,
    credentials: RegistryCredentials,
) -> Result<(), BuilderError> {
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, Default::default())?;
    let api = oci.github()?;
    let manifests = oci.manifests();
    let mut visibility = api.visibility().await?;
    if !manifests.has_initial_marker().await? {
        if visibility.is_some() {
            check_visibility(repo, visibility)?;
            if api
                .version_page(1)
                .await?
                .is_none_or(|rows| !rows.is_empty())
            {
                return Err(invalid("已有版本且缺少初始化标记，请核对缓存包和切换步骤"));
            }
        }
        manifests.write_initial_marker().await?;
        for delay in VISIBILITY_DELAYS_SECS {
            sleep(Duration::from_secs(delay)).await;
            visibility = api.visibility().await?;
            if visibility.is_some() {
                break;
            }
        }
        if !manifests.has_initial_marker().await? {
            return Err(invalid("无法核实新写入的缓存包初始化标记"));
        }
    }
    check_visibility(repo, visibility)?;
    check_anonymous(&oci).await?;
    println!("已核实私有缓存包 {repo}/nix-cache。");
    Ok(())
}
