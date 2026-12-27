//! 启动时冻结覆盖率基线。后续完整核对一次增量，再一次性替换全局生产索引。
use std::{
    collections::HashMap,
    sync::{Arc, Mutex as BlockingMutex},
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use nixcache_core::{IndexEntry, StoreHash, metadata::verified_content, signature::fingerprint};
use tokio::sync::Mutex;

use super::error::ProxyIndexError::{self, Integrity};
use crate::metadata::ReadClient;

type Entries = HashMap<StoreHash, Arc<IndexEntry>>;

struct Current {
    entries: Arc<Entries>,
    cursor: u64,
    completed: Instant,
    status: Result<(), ProxyIndexError>,
}

pub(super) struct LiveIndex {
    pub(super) client: Option<ReadClient>,
    pub(super) key: String,
    pub(super) baseline: Arc<Entries>,
    current: ArcSwap<Current>,
    sync: Mutex<()>,
    downloads: Option<BlockingMutex<HashMap<StoreHash, IndexEntry>>>,
}

// 每个游标之后的所有页都通过签名校验才会被应用。即使未命中，也必须收到完整的增量。
async fn changes(
    client: &ReadClient,
    key: &str,
    mut cursor: u64,
    entries: &mut Arc<Entries>,
) -> Result<u64, ProxyIndexError> {
    loop {
        let page = client.changes(cursor).await?;
        if page.public_key != key || (page.more && page.changes.is_empty()) {
            return Err(Integrity);
        }
        for change in page.changes {
            if change.version <= cursor {
                return Err(Integrity);
            }
            cursor = change.version;
            let hash = change.store_hash;
            if let Some(entry) = change.entry {
                if verified_content(&entry, key).ok_or(Integrity)?.0 != hash {
                    return Err(Integrity);
                }
                Arc::make_mut(entries).insert(hash, Arc::new(entry));
            } else {
                Arc::make_mut(entries).remove(&hash);
            }
        }
        if !page.more {
            return Ok(cursor);
        }
    }
}

impl LiveIndex {
    // 收尾只读最近一次已验签的生产视图，不能以构建前的覆盖率基线代替。
    pub(super) fn current(
        &self,
        hash: &StoreHash,
    ) -> Result<Option<Arc<IndexEntry>>, ProxyIndexError> {
        let state = self.current.load();
        state.status?;
        Ok(state.entries.get(hash).cloned())
    }

    // 只有完整验签的条目才进入这两个不可变视图。复用时比较全部内容指纹，
    // 无需重复验签，也不额外保留另一份可能很长的引用列表。
    pub(super) fn matches(entry: &IndexEntry, expected: &str) -> bool {
        let meta = &entry.narinfo_meta;
        fingerprint(
            &meta.store_path,
            &meta.nar_hash,
            entry.nar_size,
            &meta.references,
        )
        .is_some_and(|proof| proof == expected)
    }

    pub(super) fn covered(&self, hash: &StoreHash, expected: &str) -> bool {
        self.baseline
            .get(hash)
            .is_some_and(|entry| Self::matches(entry, expected))
    }

    pub(super) fn observe_downloads(&mut self) {
        self.downloads = Some(BlockingMutex::default());
    }

    pub(super) fn observing(&self) -> bool {
        self.downloads.is_some()
    }

    pub(super) fn record_delivery(&self, entry: &IndexEntry) {
        if let Some(hash) = entry.store_hash()
            && let Some(mut items) = self.downloads.as_ref().and_then(|items| items.lock().ok())
        {
            items.insert(hash, entry.clone());
        }
    }

    pub(super) fn delivered(&self, hash: &StoreHash, entry: &IndexEntry) -> bool {
        self.downloads
            .as_ref()
            .and_then(|items| items.lock().ok())
            .is_some_and(|items| items.get(hash) == Some(entry))
    }

    pub(super) async fn open(client: ReadClient, key: String) -> Result<Self, ProxyIndexError> {
        let page = client.index().await?;
        if page.public_key.as_deref() != Some(&key) || key.is_empty() {
            return Err(Integrity);
        }
        let mut entries = HashMap::new();
        for entry in page.entries {
            let (hash, _) = verified_content(&entry, &key).ok_or(Integrity)?;
            if entries.insert(hash, Arc::new(entry)).is_some() {
                return Err(Integrity);
            }
        }
        let mut entries = Arc::new(entries);
        let cursor = changes(&client, &key, page.cursor, &mut entries).await?;
        Ok(Self::new(Some(client), key, entries, cursor))
    }

    fn new(client: Option<ReadClient>, key: String, entries: Arc<Entries>, cursor: u64) -> Self {
        Self {
            client,
            key,
            baseline: entries.clone(),
            current: ArcSwap::from_pointee(Current {
                entries,
                cursor,
                completed: Instant::now(),
                status: Ok(()),
            }),
            sync: Mutex::new(()),
            downloads: None,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(key: &str, entries: HashMap<StoreHash, IndexEntry>) -> Self {
        let entries = entries
            .into_iter()
            .map(|(hash, entry)| (hash, Arc::new(entry)))
            .collect();
        Self::new(None, key.into(), Arc::new(entries), 0)
    }

    pub(super) fn len(&self) -> usize {
        self.current.load().entries.len()
    }

    pub(super) async fn refresh(&self) -> Result<usize, ProxyIndexError> {
        let Some(client) = &self.client else {
            return Ok(self.len());
        };
        let started = Instant::now();
        let _guard = self.sync.lock().await;
        let prior = self.current.load_full();
        // 一次完整增量能同时回答所有重叠的未命中。结束后的下一次未命中仍然重新查询。
        if prior.completed >= started {
            return prior.status.map(|_| prior.entries.len());
        }
        let mut entries = prior.entries.clone();
        let result = changes(client, &self.key, prior.cursor, &mut entries).await;
        if result.is_err() {
            entries = prior.entries.clone();
        }
        let len = entries.len();
        self.current.store(Arc::new(Current {
            entries,
            cursor: result.unwrap_or(prior.cursor),
            completed: Instant::now(),
            status: result.map(|_| ()),
        }));
        result.map(|_| len)
    }

    pub(super) async fn lookup(
        &self,
        hash: StoreHash,
        ttl: Duration,
    ) -> Result<Option<IndexEntry>, ProxyIndexError> {
        {
            let state = self.current.load();
            if state.status.is_ok()
                && state.completed.elapsed() < ttl
                && let Some(entry) = state.entries.get(&hash)
            {
                return Ok(Some(entry.as_ref().clone()));
            }
        }
        self.refresh().await?;
        let state = self.current.load();
        state.status?;
        Ok(state.entries.get(&hash).map(|entry| entry.as_ref().clone()))
    }
}
