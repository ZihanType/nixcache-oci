//! 唯一建包入口。只在核实私有空包之后提交第一份全局生产索引和账本。
use crate::error::builder_error;
use crate::validation::initialization_error;
use error2::prelude::*;
use nixcache_core::cli_result;
use std::time::Duration;

use nixcache_core::{CacheIndexRoot, Repository, UploadLedger};
use nixcache_ghcr::{
    INDEX_TAG, OciClient, OciTransport, RegistryCredentials, Visibility,
    create_tokio_reqwest_client, manifest::INITIAL_MARKER as MARKER,
};
use time::UtcDateTime;
use tokio::time::sleep;

use crate::{error::BuilderError, inputs::Inputs, production::read_contents};

// GHCR 新建的包可能稍后才在 Packages API 可见。立即查询一次，再指数退避。
const VISIBILITY_DELAYS_SECS: [u64; 4] = [0, 1, 2, 4];

fn check_visibility(repo: &Repository, visibility: Option<Visibility>) -> Result<(), BuilderError> {
    match visibility {
        Some(Visibility::Private) => Ok(()),
        Some(Visibility::Public) => builder_error::InitPackagePublic2 { repo: repo.clone() }.fail(),
        Some(Visibility::Internal) => {
            builder_error::InitPackageInternal2 { repo: repo.clone() }.fail()
        }
        None => builder_error::InitVisibilityUnavailable2 { repo: repo.clone() }.fail(),
    }
}

/// 每次发布或个人读取前复核私有性，不能沿用初始化命令或之前任务的结论。
pub async fn check_private_package<T: OciTransport + Clone>(
    oci: &OciClient<T>,
) -> Result<(), BuilderError> {
    check_visibility(
        oci.repo(),
        oci.github()
            .context(builder_error::Oci2)?
            .visibility()
            .await
            .context(builder_error::Oci2)?,
    )
    .attach()?;
    if !oci
        .manifests()
        .has_initial_marker()
        .await
        .context(builder_error::Oci2)?
    {
        return Err(initialization_error::MissingMarker2
            .build()
            .context(builder_error::Initialization2));
    }
    check_anonymous(oci).await.attach()
}

/// 正常写入共用同一门槛。恢复任务始终允许从上次中断的暂停状态重新枚举。
pub async fn check_scheduling<T: OciTransport + Clone>(
    oci: &OciClient<T>,
) -> Result<(), BuilderError> {
    let (_, enabled) = tokio::try_join!(check_private_package(oci), async {
        oci.manifests()
            .scheduling_enabled()
            .await
            .context(builder_error::Oci2)
    })?;
    if !enabled {
        return Err(initialization_error::Paused2
            .build()
            .context(builder_error::Initialization2));
    }
    Ok(())
}

/// 在调度开放后取验收时间下限。只读取当前生产清单和账本，避免重复加载所有分片。
pub async fn rebuilt_at<T: OciTransport + Clone>(
    oci: &OciClient<T>,
) -> Result<Option<String>, BuilderError> {
    let (manifest, _) = oci
        .indexes()
        .get_image_manifest(&INDEX_TAG)
        .await
        .context(builder_error::Oci2)?
        .ok_or(
            initialization_error::MissingProduction2
                .build()
                .context(builder_error::Initialization2),
        )?;
    let ledger = oci
        .retention()
        .read_ledger(&manifest)
        .await
        .context(builder_error::Oci2)?
        .ok_or(
            initialization_error::MissingLedger2
                .build()
                .context(builder_error::Initialization2),
        )?;
    Ok(ledger.into_draft().rebuilt_at.map(|at| at.to_string()))
}

async fn check_anonymous<T: OciTransport + Clone>(oci: &OciClient<T>) -> Result<(), BuilderError> {
    if !oci
        .manifests()
        .anonymous_pull_denied(&MARKER)
        .await
        .context(builder_error::Oci2)?
    {
        return Err(initialization_error::AnonymousAccess2
            .build()
            .context(builder_error::Initialization2));
    }
    Ok(())
}

pub async fn initialize_cache(
    registry: &str,
    repo: &Repository,
    credentials: RegistryCredentials,
    ctx: &Inputs,
) -> Result<(), BuilderError> {
    let oci = create_tokio_reqwest_client(registry, repo, credentials, true, ctx.transport())
        .context(builder_error::Oci2)?;
    let api = oci.github().context(builder_error::Oci2)?;
    let manifests = oci.manifests();
    let mut visibility = api.visibility().await.context(builder_error::Oci2)?;
    if !manifests
        .has_initial_marker()
        .await
        .context(builder_error::Oci2)?
    {
        if visibility.is_some() {
            check_visibility(repo, visibility).attach()?;
            if api
                .version_page(1)
                .await
                .context(builder_error::Oci2)?
                .is_none_or(|rows| !rows.is_empty())
            {
                return Err(initialization_error::Nonempty2
                    .build()
                    .context(builder_error::Initialization2));
            }
        }
        manifests
            .write_initial_marker()
            .await
            .context(builder_error::Oci2)?;
        for delay in VISIBILITY_DELAYS_SECS {
            sleep(Duration::from_secs(delay)).await;
            visibility = api.visibility().await.context(builder_error::Oci2)?;
            if visibility.is_some() {
                break;
            }
        }
        if !manifests
            .has_initial_marker()
            .await
            .context(builder_error::Oci2)?
        {
            return Err(initialization_error::MarkerWrite2
                .build()
                .context(builder_error::Initialization2));
        }
    }
    check_visibility(repo, visibility).attach()?;
    check_anonymous(&oci).await.attach()?;
    let indexes = oci.indexes();
    if let Some((manifest, _)) = indexes
        .get_image_manifest(&INDEX_TAG)
        .await
        .context(builder_error::Oci2)?
    {
        let key = ctx.public_key.as_ref();
        let (root, entries, ledger) = read_contents(&oci, &manifest, (&INDEX_TAG).into(), key)
            .await
            .attach()?;
        if root.total_entries().context(builder_error::Core2)? != entries.len()
            || ledger.uploads.len() != entries.len()
        {
            return Err(initialization_error::MissingProduction2
                .build()
                .context(builder_error::Initialization2));
        }
        cli_result!("已核实私有缓存包 {repo}/nix-cache，沿用现有索引和账本。");
        return Ok(());
    }

    // 旧包或生产入口丢失时不得重置。只允许初始化标记本身出现在版本列表中。
    let marker = manifests
        .initial_marker_digest()
        .context(builder_error::Oci2)?;
    let mut verified = false;
    for delay in VISIBILITY_DELAYS_SECS {
        sleep(Duration::from_secs(delay)).await;
        let rows = api
            .version_page(1)
            .await
            .context(builder_error::Oci2)?
            .ok_or(
                initialization_error::EmptyUnverified2
                    .build()
                    .context(builder_error::Initialization2),
            )?;
        if rows.is_empty() {
            continue;
        }
        if rows.len() != 1 || rows[0] != marker {
            return Err(initialization_error::OtherVersions2
                .build()
                .context(builder_error::Initialization2));
        }
        verified = true;
        break;
    }
    if !verified {
        return Err(initialization_error::MarkerVersion2
            .build()
            .context(builder_error::Initialization2));
    }
    let ledger = oci
        .retention()
        .write_ledger(
            &UploadLedger::for_repository(
                oci.repo().clone(),
                oci.authority().into(),
                UtcDateTime::now(),
            )
            .context(builder_error::Core2)?,
        )
        .await
        .context(builder_error::Oci2)?;
    let root = CacheIndexRoot::for_repository(oci.repo().clone(), oci.authority())
        .context(builder_error::Core2)?;
    let body = indexes
        .prepare(&root, &ledger, UtcDateTime::now())
        .await
        .context(builder_error::Oci2)?;
    if !indexes.create(&body).await.context(builder_error::Oci2)? {
        return Err(initialization_error::Concurrent2
            .build()
            .context(builder_error::Initialization2));
    }
    cli_result!("已初始化私有缓存包 {repo}/nix-cache。");
    Ok(())
}
