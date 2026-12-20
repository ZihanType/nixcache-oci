use std::{collections::HashSet, fmt};

use super::OciClient;
use crate::{error::OciError, transport::OciTransport};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageDeletionPreview {
    pub visibility: String,
    pub versions: usize,
    pub untagged_versions: usize,
    pub tags: usize,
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
        // 整包删除包括无标签版本。预览仅依赖 Packages API，旧格式和损坏的索引也能盘点。
        let api = self.client.github()?;
        let unavailable = || OciError::DeletionVerificationFailed {
            target: self.client.repo().to_owned(),
            details: "cannot confirm package or version listing".into(),
        };
        let mut preview = PackageDeletionPreview {
            visibility: api
                .visibility()
                .await?
                .ok_or_else(unavailable)?
                .as_str()
                .into(),
            ..Default::default()
        };
        let mut seen = HashSet::new();
        for page in 1.. {
            let versions = api.version_page(page).await?.ok_or_else(unavailable)?;
            // GitHub Packages API 按每页 100 个版本请求，不足一页即为末页。
            let last = versions.len() < 100;
            for version in versions {
                if !seen.insert(version.id) {
                    return Err(unavailable());
                }
                let tags = version
                    .metadata
                    .and_then(|m| m.container)
                    .and_then(|c| c.tags)
                    .map_or(0, |tags| tags.len());
                preview.tags += tags;
                preview.untagged_versions += usize::from(tags == 0);
            }
            if last {
                break;
            }
        }
        preview.versions = seen.len();
        Ok(preview)
    }

    pub async fn delete_tag(&self, tag: &str) -> Result<(), OciError> {
        self.client.github()?.delete_by_tag(tag).await
    }

    pub async fn delete_entire_package(&self) -> Result<(), OciError> {
        self.client.github()?.delete_entire_package().await
    }
}
