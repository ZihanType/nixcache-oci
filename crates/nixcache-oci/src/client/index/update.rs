use nixcache_core::{ShardedArchCacheIndexData, SystemArch};

use super::IndexClient;
use crate::{error::OciError, manifest::OciImageIndex, transport::OciTransport};

impl<'a, T: OciTransport + Clone> IndexClient<'a, T> {
    pub async fn update_single_writer<F>(&self, tag: &str, mut mutator: F) -> Result<(), OciError>
    where
        F: FnMut(Option<OciImageIndex>) -> Result<OciImageIndex, OciError>,
    {
        let existing_index = self
            .client
            .manifests()
            .fetch_artifact(tag)
            .await?
            .and_then(|artifact| artifact.manifest.as_index().cloned());
        let updated_index = mutator(existing_index)?;
        self.put(tag, &updated_index).await
    }

    pub async fn update_sharded_single_writer<F>(
        &self,
        tag: &str,
        system: &SystemArch,
        mut mutator: F,
    ) -> Result<String, OciError>
    where
        F: FnMut(Option<ShardedArchCacheIndexData>) -> Result<ShardedArchCacheIndexData, OciError>,
    {
        let arch_tag = arch_tag(tag, system);
        let existing_root = self
            .get_sharded_root(&arch_tag, system)
            .await?
            .map(|(data, _)| data);
        let updated_root = mutator(existing_root)?;
        self.push_sharded_root(&arch_tag, &updated_root).await
    }
}

fn arch_tag(tag: &str, system: &SystemArch) -> String {
    if tag.ends_with(system.as_str()) {
        tag.to_string()
    } else {
        format!("{}-{}", tag, system.as_str())
    }
}
