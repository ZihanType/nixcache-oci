use std::{collections::BTreeMap, fmt, str::FromStr};

use error2::prelude::*;
use nixcache_core::json::json_error;
use serde::Serialize;
use serde_json::to_vec;

use super::OciClient;
use crate::{
    ContentDigest, OciTag,
    backend::{
        GHCR_HOST, GitHubPackagesClient,
        ghcr::{PACKAGE_SUFFIX, PAGE_SIZE, PackageId, PackageOwner, VersionId, Visibility},
    },
    error::{DeletionError, OciError, deletion_error, oci_error},
    manifest::INITIAL_MARKER,
    transport::OciTransport,
};

/// 只有删除预览的确认值才可用于整包删除。执行前仍会重新枚举并核对当前范围。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[must_use]
pub struct DeletionConfirmation(ContentDigest);

impl FromStr for DeletionConfirmation {
    type Err = DeletionError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        ContentDigest::parse(raw)
            .attach()
            .map(Self)
            .map_err(|_| deletion_error::Confirmation2.build())
    }
}

/// 数量和确认值只来自本次核对的完整版本范围。
///
/// ~~~compile_fail
/// use nixcache_ghcr::PackageDeletionPreview;
/// fn change(preview: &mut PackageDeletionPreview) { preview.versions = 0; }
/// ~~~
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageDeletionPreview {
    target: String,
    owner: PackageOwner,
    package_id: PackageId,
    visibility: Visibility,
    versions: usize,
    untagged_versions: usize,
    tags: usize,
    versions_by_id: BTreeMap<VersionId, Vec<OciTag>>,
    confirmation: Option<DeletionConfirmation>,
}

impl PackageDeletionPreview {
    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn visibility(&self) -> Visibility {
        self.visibility
    }

    pub fn versions(&self) -> usize {
        self.versions
    }

    pub fn untagged_versions(&self) -> usize {
        self.untagged_versions
    }

    pub fn tags(&self) -> usize {
        self.tags
    }

    /// `None` 表示预览没有产生可用于删除的确认值，不能批准后续删除。
    pub fn confirmation(&self) -> Option<&DeletionConfirmation> {
        self.confirmation.as_ref()
    }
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
        self.preview(&self.client.github().attach()?).await.attach()
    }

    async fn preview(
        &self,
        api: &GitHubPackagesClient<T>,
    ) -> Result<PackageDeletionPreview, OciError> {
        // 整包删除包括无标签版本。预览仅依赖 Packages API，旧格式和损坏的索引也能盘点。
        let unavailable = || {
            deletion_error::Scope2
                .build()
                .context(oci_error::DeletionVerificationFailed2 {
                    target: self.client.repo().to_owned(),
                })
        };
        let package = api.package().await.attach()?.ok_or_else(unavailable)?;
        let mut versions_by_id = BTreeMap::new();
        for page in 1.. {
            let versions = api
                .tagged_page(page)
                .await
                .attach()?
                .ok_or_else(unavailable)?;
            // GitHub Packages API 按每页 100 个版本请求，不足一页即为末页。
            let last = versions.len() < PAGE_SIZE;
            for (id, tags) in versions {
                if versions_by_id.insert(id, tags).is_some() {
                    return Err(unavailable());
                }
            }
            if last {
                break;
            }
        }
        if versions_by_id.len() != package.version_count
            || api.package().await.attach()?.as_ref() != Some(&package)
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
            let scope = to_vec(&(&package, &versions_by_id))
                .context(json_error::Encode2)
                .context(oci_error::Json2)?;
            Some(DeletionConfirmation(ContentDigest::from_bytes(&scope)))
        };
        Ok(PackageDeletionPreview {
            target: format!("{GHCR_HOST}/{}/{PACKAGE_SUFFIX}", self.client.repo()),
            owner: package.owner,
            package_id: package.id,
            visibility: package.visibility,
            versions: versions_by_id.len(),
            untagged_versions: versions_by_id
                .values()
                .filter(|tags| tags.is_empty())
                .count(),
            tags: versions_by_id
                .values()
                .map(Vec::len)
                .try_fold(0usize, usize::checked_add)
                .ok_or_else(unavailable)?,
            versions_by_id,
            confirmation,
        })
    }

    #[cfg(test)]
    pub(crate) async fn delete_tag(&self, tag: &OciTag) -> Result<(), OciError> {
        self.client
            .github()
            .attach()?
            .delete_by_tag(tag)
            .await
            .attach()
    }

    /// 返回是否提交了整包删除。空包不生成确认值，也不发送 DELETE。
    pub(crate) async fn delete_entire_package(
        &self,
        confirmation: &DeletionConfirmation,
    ) -> Result<bool, OciError> {
        let api = self.client.github().attach()?;
        let preview = self.preview(&api).await.attach()?;
        let Some(expected) = preview.confirmation else {
            return Ok(false);
        };
        if &expected != confirmation {
            return Err(deletion_error::Confirmation2.build().context(
                oci_error::DeletionVerificationFailed2 {
                    target: self.client.repo().clone(),
                },
            ));
        }
        api.delete_entire_package().await.attach()?;
        Ok(true)
    }
}
