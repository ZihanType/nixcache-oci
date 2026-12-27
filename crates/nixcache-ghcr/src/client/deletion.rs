use std::{collections::BTreeMap, fmt};

use serde::Serialize;
use serde_json::to_vec;

use super::{OciClient, endpoint::compute_sha256_digest};
use crate::{
    backend::{
        GHCR_HOST, GitHubPackagesClient,
        ghcr::{PACKAGE_SUFFIX, PackageOwner},
    },
    error::OciError,
    manifest::INITIAL_MARKER,
    transport::OciTransport,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageDeletionPreview {
    pub target: String,
    owner: PackageOwner,
    package_id: u64,
    pub visibility: String,
    pub versions: usize,
    pub untagged_versions: usize,
    pub tags: usize,
    versions_by_id: BTreeMap<u64, Vec<String>>,
    pub confirmation: Option<String>,
}

impl fmt::Display for PackageDeletionPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} package, {} versions ({} untagged), {} tags",
            self.visibility, self.versions, self.untagged_versions, self.tags
        )
    }
}

pub struct DeletionClient<'a, T: OciTransport> {
    pub(super) client: &'a OciClient<T>,
}

impl<'a, T: OciTransport + Clone> DeletionClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    pub async fn preview_package(&self) -> Result<PackageDeletionPreview, OciError> {
        self.preview(&self.client.github()?).await
    }

    async fn preview(
        &self,
        api: &GitHubPackagesClient<T>,
    ) -> Result<PackageDeletionPreview, OciError> {
        // 整包删除包括无标签版本。预览仅依赖 Packages API，旧格式和损坏的索引也能盘点。
        let unavailable = || OciError::DeletionVerificationFailed {
            target: self.client.repo().to_owned(),
            details: "无法核实目标包、归属或完整的版本及标签列表，请检查权限和并发写入".into(),
        };
        let package = api.package().await?.ok_or_else(unavailable)?;
        let mut versions_by_id = BTreeMap::new();
        for page in 1.. {
            let versions = api.version_page(page).await?.ok_or_else(unavailable)?;
            // GitHub Packages API 按每页 100 个版本请求，不足一页即为末页。
            let last = versions.len() < 100;
            for version in versions {
                let mut tags = version
                    .metadata
                    .and_then(|m| m.container)
                    .and_then(|c| c.tags)
                    .ok_or_else(unavailable)?;
                tags.sort();
                if version.id == 0 || versions_by_id.insert(version.id, tags).is_some() {
                    return Err(unavailable());
                }
            }
            if last {
                break;
            }
        }
        if versions_by_id.len() != package.version_count
            || api.package().await?.as_ref() != Some(&package)
        {
            return Err(unavailable());
        }
        // 确认值绑定完整目标、包和归属 ID、可见性以及所有版本 ID 与标签。排序消除分页顺序差异。
        let marker_only = versions_by_id.len() == 1
            && versions_by_id
                .values()
                .all(|tags| tags == &[INITIAL_MARKER]);
        let confirmation = if versions_by_id.is_empty() || marker_only {
            None
        } else {
            let scope = to_vec(&(&package, &versions_by_id))?;
            Some(compute_sha256_digest(&scope))
        };
        Ok(PackageDeletionPreview {
            target: format!("{GHCR_HOST}/{}/{PACKAGE_SUFFIX}", self.client.repo()),
            owner: package.owner,
            package_id: package.id,
            visibility: package.visibility.as_str().into(),
            versions: versions_by_id.len(),
            untagged_versions: versions_by_id
                .values()
                .filter(|tags| tags.is_empty())
                .count(),
            tags: versions_by_id.values().map(Vec::len).sum(),
            versions_by_id,
            confirmation,
        })
    }

    pub async fn delete_tag(&self, tag: &str) -> Result<(), OciError> {
        self.client.github()?.delete_by_tag(tag).await
    }

    /// 返回是否提交了整包删除。空包不生成确认值，也不发送 DELETE。
    pub async fn delete_entire_package(&self, confirmation: &str) -> Result<bool, OciError> {
        let api = self.client.github()?;
        let preview = self.preview(&api).await?;
        let Some(expected) = preview.confirmation else {
            return Ok(false);
        };
        if expected != confirmation {
            return Err(OciError::DeletionVerificationFailed {
                target: preview.target,
                details: "确认值不匹配，请重新执行 --dry-run 并核对归属和删除范围".into(),
            });
        }
        api.delete_entire_package().await?;
        Ok(true)
    }
}
