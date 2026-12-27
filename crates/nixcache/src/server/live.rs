//! 只读代理启动时保留覆盖率基线。所有命中包括远端补查都按本机固定公钥验签。
use std::{collections::HashMap, sync::Arc};

use arc_swap::ArcSwap;
use nixcache_core::{IndexEntry, StoreHash, metadata::verified_content};

use super::error::ProxyIndexError::{self, Integrity, Unavailable};
use crate::metadata::MetadataClient;

type Entries = HashMap<StoreHash, IndexEntry>;

pub(super) struct LiveIndex {
    client: MetadataClient,
    pub(super) key: String,
    pub(super) baseline: Arc<Entries>,
    entries: ArcSwap<Entries>,
}

impl LiveIndex {
    pub(super) async fn open(client: MetadataClient, key: String) -> Result<Self, ProxyIndexError> {
        let baseline = Arc::new(Self::load(&client, &key).await?);
        Ok(Self {
            client,
            key,
            entries: ArcSwap::new(baseline.clone()),
            baseline,
        })
    }

    async fn load(client: &MetadataClient, key: &str) -> Result<Entries, ProxyIndexError> {
        let mut entries = HashMap::new();
        for entry in client.index().await.map_err(|_| Unavailable)?.entries {
            let (hash, _) = verified_content(&entry, key).ok_or(Integrity)?;
            if entries.insert(hash, entry).is_some() {
                return Err(Integrity);
            }
        }
        Ok(entries)
    }

    pub(super) fn len(&self) -> usize {
        self.entries.load().len()
    }

    pub(super) async fn refresh(&self) -> Result<usize, ProxyIndexError> {
        let latest = Self::load(&self.client, &self.key).await?;
        let len = latest.len();
        self.entries.store(latest.into());
        Ok(len)
    }

    pub(super) async fn lookup(
        &self,
        hash: StoreHash,
    ) -> Result<Option<IndexEntry>, ProxyIndexError> {
        if let Some(entry) = self.entries.load().get(&hash) {
            return Ok(Some(entry.clone()));
        }
        // CI 不缓存未命中。只补查指定路径，查询失败时禁止回源。
        let Some(artifact) = self
            .client
            .lookup(hash.clone())
            .await
            .map_err(|_| Unavailable)?
        else {
            return Ok(None);
        };
        let entry = artifact.entry;
        if verified_content(&entry, &self.key).ok_or(Integrity)?.0 != hash {
            return Err(Integrity);
        }
        Ok(Some(entry))
    }
}
