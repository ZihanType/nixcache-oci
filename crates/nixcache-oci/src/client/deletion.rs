mod discovery;

use super::OciClient;
use crate::{error::OciError, transport::OciTransport};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageDeletionPreview {
    pub tags_discovered: usize,
    pub manifests_discovered: usize,
    pub blobs_discovered: usize,
}

pub struct DeletionClient<'a, T: OciTransport> {
    pub(super) client: &'a OciClient<T>,
}

impl<'a, T: OciTransport + Clone> DeletionClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    pub async fn preview_package(&self) -> Result<PackageDeletionPreview, OciError> {
        Ok(self.discover_tag_reachable_graph().await?.summary())
    }

    pub async fn delete_tag(&self, tag: &str) -> Result<(), OciError> {
        self.client.github()?.delete_by_tag(tag).await
    }

    pub async fn delete_entire_package(&self) -> Result<(), OciError> {
        self.client.github()?.delete_entire_package().await
    }
}
