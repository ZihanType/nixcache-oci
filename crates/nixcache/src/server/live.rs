//! 启动时冻结覆盖率基线。新快照的索引、账本和签名全都核实后才一次替换当前视图。
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as BlockingMutex},
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use nixcache_core::{IndexEntry, StoreHash, metadata::OfficialEvidence};
use nixcache_ghcr::{ContentDigest, OciClient, ReqwestTransport};
use tokio::sync::Mutex;

use super::{error::ProxyIndexError, health::ReadHealth, personal::check_package};
use crate::{
    BuilderError,
    nix::{diagnostic::Cause, exporter::ExportPhase},
    production::{Entries, Production, Proofs},
};

struct Current {
    official: Arc<Proofs>,
    isolated: Arc<HashSet<StoreHash>>,
    entries: Arc<Entries>,
    digest: String,
    completed: Instant,
    status: Result<(), ProxyIndexError>,
}

pub(super) enum Evidence {
    Isolated,
    Private(Arc<IndexEntry>),
    Official(OfficialEvidence),
}

pub(super) struct LiveIndex {
    client: Option<OciClient<ReqwestTransport>>,
    pinned: Option<ContentDigest>,
    personal: bool,
    pub(super) key: String,
    pub(super) baseline: Arc<Entries>,
    current: ArcSwap<Current>,
    sync: Mutex<()>,
    pub(super) build_health: Option<ReadHealth>,
    downloads: Option<BlockingMutex<HashMap<StoreHash, IndexEntry>>>,
}

fn read_error(error: &BuilderError) -> ProxyIndexError {
    match error {
        BuilderError::Oci(error) => ProxyIndexError::from_read(error),
        _ => ProxyIndexError::Integrity,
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

    // 构建代理同一次读取核对私有项或官方证明，禁止跨快照拼接。
    pub(super) fn evidence(&self, hash: &StoreHash) -> Result<Option<Evidence>, ProxyIndexError> {
        let state = self.current.load();
        state.status?;
        if let Some(entry) = state.entries.get(hash) {
            return Ok(Some(Evidence::Private(entry.clone())));
        }
        if let Some(proof) = state.official.get(hash) {
            return Ok(Some(Evidence::Official(proof.clone())));
        }
        Ok(state.isolated.contains(hash).then_some(Evidence::Isolated))
    }

    // 只有完整验签的条目才进入这两个不可变视图。复用时比较全部内容指纹，
    // 无需重复验签，也不额外保留另一份可能很长的引用列表。
    pub(super) fn matches(entry: &IndexEntry, expected: &str) -> bool {
        entry.fingerprint().as_deref() == Some(expected)
    }

    pub(super) fn covered(&self, hash: &StoreHash, expected: &str) -> bool {
        self.baseline
            .get(hash)
            .is_some_and(|entry| Self::matches(entry, expected))
    }

    pub(super) fn observe_downloads(&mut self) {
        self.build_health = Some(ReadHealth::build(&self.key));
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

    pub(super) async fn open_personal(
        client: OciClient<ReqwestTransport>,
        key: String,
        pinned: Option<ContentDigest>,
    ) -> Result<Self, ProxyIndexError> {
        check_package(&client).await?;
        let mut live = Self::open(client, key, pinned).await?;
        live.personal = true;
        Ok(live)
    }

    pub(super) async fn open(
        client: OciClient<ReqwestTransport>,
        key: String,
        pinned: Option<ContentDigest>,
    ) -> Result<Self, ProxyIndexError> {
        let snapshot = Production::load(&client, &key, pinned.as_ref())
            .await
            .map_err(|error| read_error(&error))?;
        let digest = snapshot.digest().to_owned();
        let (entries, proofs, isolated) = snapshot.into_views();
        Ok(Self::new(
            Some(client),
            key,
            entries,
            proofs,
            isolated,
            digest,
            pinned,
        ))
    }

    fn new(
        client: Option<OciClient<ReqwestTransport>>,
        key: String,
        entries: Arc<Entries>,
        proofs: Proofs,
        isolated: HashSet<StoreHash>,
        digest: String,
        pinned: Option<ContentDigest>,
    ) -> Self {
        Self {
            personal: false,
            client,
            pinned,
            key,
            baseline: entries.clone(),
            current: ArcSwap::from_pointee(Current {
                official: Arc::new(proofs),
                isolated: Arc::new(isolated),
                entries,
                digest,
                completed: Instant::now(),
                status: Ok(()),
            }),
            sync: Mutex::new(()),
            build_health: None,
            downloads: None,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(key: &str, entries: HashMap<StoreHash, IndexEntry>) -> Self {
        let entries = entries
            .into_iter()
            .map(|(hash, entry)| (hash, Arc::new(entry)))
            .collect();
        Self::new(
            None,
            key.into(),
            Arc::new(entries),
            Proofs::new(),
            HashSet::new(),
            String::new(),
            None,
        )
    }

    pub(super) fn len(&self) -> usize {
        self.current.load().entries.len()
    }

    pub(super) async fn refresh(&self) -> Result<usize, ProxyIndexError> {
        self.refresh_for(ExportPhase::Background).await
    }

    pub(super) async fn refresh_for(&self, phase: ExportPhase) -> Result<usize, ProxyIndexError> {
        let Some(client) = &self.client else {
            return Ok(self.len());
        };
        let started = Instant::now();
        let _guard = self.sync.lock().await;
        let prior = self.current.load_full();
        // 同批并发请求共享一次刷新。更新失败后旧内容只能保留为基线，不能继续提供或回源。
        if prior.completed >= started {
            return prior.status.map(|_| prior.entries.len());
        }
        // 个人代理手动、定时和缺失确认都要复核包。核验和快照共用一次原子切换。
        let result = async {
            if self.personal {
                check_package(client).await?;
            }
            // 在合并并发刷新、对外简化错误之前记录实际请求及原始错误链。
            let failures = self.build_health.as_ref().and_then(|h| h.failures.as_ref());
            let observed = failures.map(|f| f.observe(client, "indexRefresh", phase, 0, ""));
            Production::load(
                observed.as_ref().unwrap_or(client),
                &self.key,
                self.pinned.as_ref(),
            )
            .await
            .map_err(|error| {
                let outer = read_error(&error);
                if let Some(failures) = failures {
                    let cause = Cause::project("indexRefresh", &error).context(outer.variant());
                    failures.record(phase, 0, "failed", cause, "");
                }
                outer
            })
        }
        .await;
        let (entries, official, isolated, digest, status) = match result {
            Ok(snapshot) => {
                let digest = snapshot.digest().to_owned();
                let (entries, proofs, isolated) = snapshot.into_views();
                (
                    entries,
                    Arc::new(proofs),
                    Arc::new(isolated),
                    digest,
                    Ok(()),
                )
            }
            Err(error) => (
                prior.entries.clone(),
                prior.official.clone(),
                prior.isolated.clone(),
                prior.digest.clone(),
                Err(error),
            ),
        };
        let len = entries.len();
        self.current.store(Arc::new(Current {
            official,
            isolated,
            entries,
            digest,
            completed: Instant::now(),
            status,
        }));
        status.map(|_| len)
    }

    pub(super) fn digest(&self) -> String {
        self.current.load().digest.clone()
    }

    pub(super) async fn ensure_current(&self, ttl: Duration) -> Result<(), ProxyIndexError> {
        {
            let state = self.current.load();
            if state.status.is_ok() && (self.pinned.is_some() || state.completed.elapsed() < ttl) {
                return Ok(());
            }
        }
        self.refresh().await.map(|_| ())
    }

    pub(super) async fn lookup(
        &self,
        hash: StoreHash,
        ttl: Duration,
    ) -> Result<Option<IndexEntry>, ProxyIndexError> {
        self.ensure_current(ttl).await?;
        let state = self.current.load();
        state.status?;
        if state.isolated.contains(&hash) {
            return Err(ProxyIndexError::Isolated);
        }
        Ok(state.entries.get(&hash).map(|e| e.as_ref().clone()))
    }
}
