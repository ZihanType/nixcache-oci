//! 全局生产快照。所有读取和后续写入都以同一份已提交的 OCI 清单为准。
mod maintenance;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    marker::PhantomData,
    ops::Deref,
    slice::from_ref,
    sync::Arc,
};

use error2::prelude::*;
use futures_util::{StreamExt, TryStreamExt, stream};
#[cfg(test)]
pub(crate) use maintenance::isolate;
pub(crate) use maintenance::{Changes, Pending};
use nixcache_core::{
    CacheIndexRoot, FrozenAt, IndexEntry, NarDigest, PublicKey, ShardDataPayload, ShardDescriptor,
    ShardId, StoreHash, StorePath, Timestamp, UploadLedger, UploadLedgerDraft,
    error::core_error,
    metadata::OfficialEvidence,
    partition_entries_by_shard,
    retention::{Isolation, ManagedArchive},
    signature::verify_signature,
};
use nixcache_ghcr::{
    ContentDigest, INDEX_TAG, ManifestReference, OciClient, OciTransport, PreparedIndex,
    roles::{Metadata, Publish, Replace},
};
use serde::{Deserialize, Serialize, Serializer};
use time::UtcDateTime;

use crate::{
    BuilderError,
    error::builder_error,
    init::check_scheduling,
    nix::exporter::ExportedStorePath,
    registry::Access,
    round::{CommitPlan, unique_set},
    snapshot::archives::verify_uploaded,
    validation::production_error,
};

// 索引层并发占用默认 OCI 缓冲读取额度的一半，其余名额供并行读取使用。
const CONCURRENCY: usize = 8;

pub(crate) type Proofs = BTreeMap<StoreHash, OfficialEvidence>;
pub(crate) type Entries = HashMap<StoreHash, Arc<ExportedStorePath>>;
pub(crate) type LiveEntries = HashMap<StoreHash, Arc<IndexEntry>>;

/// 同一次读取的根和相互绑定的账本、路径。只能通过读入或封存建立关联。
#[must_use]
pub(crate) struct Contents {
    root: CacheIndexRoot,
    linked: LinkedIndex,
}
impl Contents {
    pub(crate) fn len(&self) -> usize {
        self.linked.entries.len()
    }

    pub(crate) fn total(&self) -> usize {
        self.root.total_entries()
    }
}
#[must_use]
pub(crate) struct LinkedIndex {
    entries: Entries,
    ledger: UploadLedger,
}
impl LinkedIndex {
    pub(crate) fn into_parts(self) -> (Entries, UploadLedger) {
        (self.entries, self.ledger)
    }
}

#[must_use]
struct LinkedView<'a> {
    entries: &'a Entries,
    ledger: &'a UploadLedgerDraft,
}

#[must_use]
struct MatchedPlan<'p, 'a> {
    staged: &'p Staged,
    selected: BTreeMap<StoreHash, &'a ExportedStorePath>,
}

/// 仅允许从计划已选中且生产内容相同的集合读取修复依据。
#[must_use]
pub(crate) struct PublishedSelection<'a> {
    production: &'a Production,
    selected: BTreeMap<StoreHash, &'a ExportedStorePath>,
}
impl<'a> PublishedSelection<'a> {
    pub(crate) fn selected(&self, hash: &StoreHash) -> Result<&'a ExportedStorePath, BuilderError> {
        self.selected
            .get(hash)
            .copied()
            .context(production_error::PlanSelection2)
            .context(builder_error::Production2)
    }

    pub(crate) fn digest(&self) -> &ContentDigest {
        self.production.digest()
    }

    pub(crate) fn key(&self) -> &PublicKey {
        self.production.key()
    }
}
/// 载入的快照只读。维护操作必须先取得草稿，所有关联在生成待提交清单前再次核实。
#[must_use]
pub(crate) struct Production(ProductionDraft);

impl Deref for Production {
    type Target = ProductionDraft;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[must_use]
pub(crate) struct ProductionDraft {
    digest: ContentDigest,
    manifest: PreparedIndex,
    key: PublicKey,
    root: CacheIndexRoot,
    pub(crate) entries: Arc<Entries>,
    pub(crate) ledger: UploadLedgerDraft,
    isolated: HashSet<StoreHash>,
}

/// 未对外提供反序列化入口。维护操作只能提交由当前生产草稿生成的清单。
#[must_use]
pub(crate) struct CheckedIndex<'a, R>(&'a PreparedIndex, PhantomData<R>);
impl<'a, R> CheckedIndex<'a, R> {
    pub(crate) fn index(self) -> &'a PreparedIndex {
        self.0
    }
}

#[must_use]
struct Staged {
    previous: ContentDigest,
    index: PreparedIndex,
    frozen_at: FrozenAt,
}

impl Serialize for Staged {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Fields<'a> {
            previous: &'a ContentDigest,
            body: &'a str,
            digest: &'a ContentDigest,
            frozen_at: FrozenAt,
        }
        Fields {
            previous: &self.previous,
            body: self.index.body(),
            digest: self.index.digest(),
            frozen_at: self.frozen_at,
        }
        .serialize(serializer)
    }
}

/// 计划与验收快照持有同一份生产清单，不在提交或重试时重选归档。
#[must_use]
#[derive(Serialize, Deserialize)]
#[serde(try_from = "PreparedWire")]
pub(crate) struct Prepared {
    #[serde(flatten)]
    staged: Staged,
    selected: BTreeMap<StoreHash, IndexEntry>,
    changed: BTreeSet<StoreHash>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedWire {
    previous: ContentDigest,
    body: String,
    digest: ContentDigest,
    frozen_at: FrozenAt,
    selected: BTreeMap<StoreHash, IndexEntry>,
    #[serde(deserialize_with = "unique_set")]
    changed: BTreeSet<StoreHash>,
}

impl Staged {
    fn try_new(previous: ContentDigest, index: PreparedIndex) -> Result<Self, BuilderError> {
        if index.digest() == &previous {
            return Err(production_error::PlanManifest2
                .build()
                .context(builder_error::Production2));
        }
        Ok(Self {
            previous,
            frozen_at: index
                .created()
                .unix_timestamp()
                .try_into()
                .context(builder_error::Core2)?,
            index,
        })
    }

    pub(crate) fn digest(&self) -> &ContentDigest {
        self.index.digest()
    }
}

impl TryFrom<PreparedWire> for Prepared {
    type Error = BuilderError;

    fn try_from(wire: PreparedWire) -> Result<Self, Self::Error> {
        let staged = Staged::try_new(
            wire.previous,
            PreparedIndex::parse(wire.body).context(builder_error::Oci2)?,
        )
        .attach()?;
        if staged.digest() != &wire.digest || staged.frozen_at != wire.frozen_at {
            return Err(production_error::PlanManifest2
                .build()
                .context(builder_error::Production2));
        }
        Self::try_new(staged, wire.selected, wire.changed).attach()
    }
}

impl Prepared {
    fn try_new(
        staged: Staged,
        selected: BTreeMap<StoreHash, IndexEntry>,
        changed: BTreeSet<StoreHash>,
    ) -> Result<Self, BuilderError> {
        if changed.iter().any(|hash| !selected.contains_key(hash))
            || selected.iter().any(|(hash, entry)| {
                entry.store_hash() != hash
                    || entry.manifest.is_none()
                    || entry.narinfo_meta.file_size.is_none()
            })
        {
            return Err(production_error::PlanSelection2
                .build()
                .context(builder_error::Production2));
        }
        Ok(Self {
            staged,
            selected,
            changed,
        })
    }

    pub(crate) fn frozen_at(&self) -> FrozenAt {
        self.staged.frozen_at
    }

    pub(crate) fn created(&self) -> UtcDateTime {
        self.staged.index.created()
    }

    pub(crate) fn digest(&self) -> &ContentDigest {
        self.staged.digest()
    }

    pub(crate) fn body(&self) -> &str {
        self.staged.index.body()
    }

    pub(crate) fn selected(&self) -> &BTreeMap<StoreHash, IndexEntry> {
        &self.selected
    }

    pub(crate) fn changed(&self) -> &BTreeSet<StoreHash> {
        &self.changed
    }

    fn match_contents<'a>(
        &self,
        view: LinkedView<'a>,
    ) -> Result<MatchedPlan<'_, 'a>, BuilderError> {
        let LinkedView { entries, ledger } = view;
        let previous = NarDigest::parse(self.staged.previous.as_str())
            .context(core_error::Type2)
            .context(builder_error::Core2)?;
        if !ledger.history.contains(&previous)
            || ledger.updated.utc() != self.staged.index.created()
        {
            return Err(production_error::PlanManifest2
                .build()
                .context(builder_error::Production2));
        }
        let hidden = isolated(entries, ledger).attach()?;
        let selected = self
            .selected
            .iter()
            .map(|(hash, entry)| {
                let stored = entries
                    .get(hash)
                    .filter(|path| !hidden.contains(hash) && path.entry() == entry)
                    .context(production_error::PlanSelection2)
                    .context(builder_error::Production2)?;
                Ok((hash.clone(), stored.as_ref()))
            })
            .collect::<Result<_, BuilderError>>()
            .attach()?;
        Ok(MatchedPlan {
            staged: &self.staged,
            selected,
        })
    }

    pub(crate) fn published<'a>(
        &self,
        published: &'a Production,
    ) -> Result<PublishedSelection<'a>, BuilderError> {
        if published.digest() != self.digest() {
            return Err(production_error::PlanManifest2
                .build()
                .context(builder_error::Production2));
        }
        let selected = self
            .match_contents(LinkedView {
                entries: &published.entries,
                ledger: &published.ledger,
            })
            .attach()?
            .selected;
        Ok(PublishedSelection {
            production: published,
            selected,
        })
    }
}

/// 只有已核对原始回执、范围和调用身份的计划才可提交；重读冻结清单中的不可变层。
pub(crate) async fn commit_plan(
    permit: CommitPlan<'_>,
    oci: &Access<Publish>,
) -> Result<(), BuilderError> {
    let plan = permit.plan();
    let prepared = plan.prepared();
    let contents = read_contents(
        oci,
        &prepared.staged.index,
        ManifestReference::Digest(prepared.digest()),
        Some(plan.key()),
    )
    .await
    .attach()?;
    let matched = prepared
        .match_contents(LinkedView {
            entries: &contents.linked.entries,
            ledger: &contents.linked.ledger,
        })
        .attach()?;
    matched.staged.commit(oci).await.attach()
}

pub(crate) fn publication_time() -> UtcDateTime {
    // 仅回环测试可冻结时钟，精确检查截止秒。
    #[cfg(feature = "test-ghcr")]
    if let Some(at) = fixtures::get().test_time {
        return UtcDateTime::from_unix_timestamp(at).expect("有效测试时间");
    }
    UtcDateTime::now()
}

impl Production {
    pub(crate) fn key(&self) -> &PublicKey {
        &self.key
    }

    /// 信任根来自调用方。即使索引为空，曾发布过的包也不能自行更换签名密钥。
    pub(crate) async fn load<T: OciTransport + Clone>(
        oci: &OciClient<T>,
        key: &PublicKey,
        digest: Option<&ContentDigest>,
    ) -> Result<Self, BuilderError> {
        let tag = INDEX_TAG;
        let reference = digest.map_or(ManifestReference::Tag(&tag), ManifestReference::Digest);
        let indexes = oci.indexes();
        let manifest = indexes
            .get_image_manifest(reference)
            .await
            .context(builder_error::Oci2)?
            .ok_or(
                production_error::MissingSnapshot2
                    .build()
                    .context(builder_error::Production2),
            )?;
        let digest = manifest.digest().clone();
        let Contents {
            root,
            linked: LinkedIndex { entries, ledger },
        } = read_contents(oci, &manifest, reference, Some(key))
            .await
            .attach()?;
        let mut ledger = ledger.into_draft();
        // 清单摘要依赖账本字节，只能在回读时绑定。后续替换生产入口时保留首次提交的摘要。
        for (at, source) in &mut ledger.pending_commits {
            match source {
                None if *at == ledger.updated => {
                    *source = Some(
                        NarDigest::parse(digest.as_str())
                            .context(core_error::Type2)
                            .context(builder_error::Core2)?,
                    )
                }
                Some(prior) if ledger.history.contains(prior) => {}
                _ => {
                    return Err(production_error::RenewalMismatch2
                        .build()
                        .context(builder_error::Production2));
                }
            }
        }
        Ok(Self(ProductionDraft {
            digest,
            manifest,
            root,
            key: key.clone(),
            isolated: isolated(&entries, &ledger).attach()?,
            entries: Arc::new(entries),
            ledger,
        }))
    }

    pub(crate) fn into_views(self) -> (Arc<LiveEntries>, Proofs, HashSet<StoreHash>) {
        let mut draft = self.0;
        if !draft.isolated.is_empty() {
            Arc::make_mut(&mut draft.entries).retain(|hash, _| !draft.isolated.contains(hash));
        }
        // 构建仍需区分官方依赖与故障私有项。代理按隔离集合拒绝两者的读取和回源。
        (
            Arc::new(
                Arc::unwrap_or_clone(draft.entries)
                    .into_iter()
                    .map(|(hash, entry)| (hash, Arc::new(Arc::unwrap_or_clone(entry).into_entry())))
                    .collect(),
            ),
            draft.ledger.official,
            draft.isolated,
        )
    }

    /// 接受已核准范围内的上传和续期集合。现有压缩归档仍有效时优先复用。
    pub(crate) async fn prepare(
        self,
        oci: &Access<Publish>,
        uploads: Vec<ExportedStorePath>,
        observed: &HashSet<StoreHash>,
        official: Vec<OfficialEvidence>,
    ) -> Result<Prepared, BuilderError> {
        check_scheduling(oci).await.attach()?;
        let mut draft = self.0;
        let entries = Arc::make_mut(&mut draft.entries);
        let key = &draft.key;
        let ledger = &mut draft.ledger;
        let mut dirty = HashSet::new();
        let mut changed = BTreeSet::new();
        let mut restored = HashSet::new();
        for uploaded in uploads {
            let hash = uploaded.store_hash().clone();
            // 导出或回执取证后仍需按本次发布的目标包和信任根确认。
            let verified = verify_entry(oci, &hash, uploaded.into_entry(), key).attach()?;
            let manifest_digest = verified.manifest_digest().clone();
            let file_size = verified.file_size();
            let mut entry = verified;
            if !observed.contains(&hash) {
                return Err(production_error::UploadMismatch2
                    .build()
                    .context(builder_error::Production2));
            }
            if let Some(proof) = ledger.missing_content.remove(&hash)
                && entry.fingerprint() != proof.fingerprint()
            {
                return Err(production_error::RepairConflict2
                    .build()
                    .context(builder_error::Production2));
            }
            if let Some(existing) = entries.get(&hash) {
                if existing.fingerprint() != entry.fingerprint() {
                    return Err(production_error::ContentConflict2
                        .build()
                        .context(builder_error::Production2));
                }
                // 已隔离的归档只能由相同原始内容的受信候选替代。沿用原条目的添加时间。
                if !matches!(
                    ledger.isolated.get(&hash),
                    Some(Isolation::Archive | Isolation::Manifest)
                ) {
                    continue;
                }
                entry.preserve_added(existing);
                ledger.isolated.remove(&hash);
                restored.insert(entry.nar_digest.clone());
                changed.insert(hash.clone());
                if existing.manifest == entry.manifest {
                    continue;
                }
                let old = existing.manifest_digest();
                ledger
                    .retired_paths
                    .insert(old.clone(), existing.narinfo_meta.store_path.clone());
            }
            let artifact = ManagedArchive::try_new(entry.nar_digest.clone(), file_size)
                .context(builder_error::Core2)?;
            if ledger
                .manifests
                .insert(manifest_digest.clone(), artifact.clone())
                .is_some_and(|old| old != artifact)
            {
                return Err(production_error::SharedArchiveConflict2
                    .build()
                    .context(builder_error::Production2));
            }
            ledger.retired_paths.remove(&manifest_digest);
            dirty.insert(hash.shard_id());
            changed.insert(hash.clone());
            ledger.unverified.remove(&hash);
            entries.insert(hash, Arc::new(entry));
        }

        // 共享正文恢复后逐条核对清单；缺少独立清单的同正文路径仍不可读。
        if !restored.is_empty() {
            for (hash, entry) in entries.iter() {
                if ledger.isolated.get(hash) == Some(&Isolation::Archive)
                    && restored.contains(&entry.nar_digest)
                {
                    if present(oci, key, entry).await.attach()? {
                        ledger.isolated.remove(hash);
                        ledger.repaired.insert(hash.clone());
                    } else {
                        ledger.isolated.insert(hash.clone(), Isolation::Manifest);
                    }
                }
            }
        }
        for proof in official {
            let verified = proof.verify().ok_or(
                production_error::OfficialSignature2
                    .build()
                    .context(builder_error::Production2),
            )?;
            let hash = verified.content().hash().clone();
            if ledger.unverified.contains(&hash) {
                return Err(production_error::UnverifiedPrivate2
                    .build()
                    .context(builder_error::Production2));
            }
            if let Some(old) = ledger.official.get(&hash)
                && old
                    .verify()
                    .is_none_or(|prior| prior.content() != verified.content())
            {
                return Err(production_error::OfficialConflict2
                    .build()
                    .context(builder_error::Production2));
            }
            ledger.official.insert(hash, proof);
        }
        // 两平台可能分别上传、免传同一路径。沿用经核实的私有项前先核对两个指纹。
        for hash in entries.keys() {
            if let Some(proof) = ledger.official.remove(hash)
                && proof
                    .verify()
                    .is_none_or(|verified| entries[hash].content() != *verified.content())
            {
                return Err(production_error::PrivateConflict2
                    .build()
                    .context(builder_error::Production2));
            }
        }
        ledger
            .unresolved
            .retain(|path| !resolved(path, entries, &ledger.official));
        let hidden = isolated(entries, ledger).attach()?;
        if observed.iter().any(|hash| hidden.contains(hash)) {
            return Err(production_error::Quarantined2
                .build()
                .context(builder_error::Production2));
        }
        for hash in observed {
            if ledger.repaired.remove(hash) {
                changed.insert(hash.clone());
            }
        }
        let now = publication_time();
        ledger
            .refresh_closure(
                entries.iter().map(|(hash, entry)| (hash, entry.entry())),
                observed,
                now,
            )
            .context(builder_error::Core2)?;
        let selected = observed
            .iter()
            .map(|hash| {
                let entry = entries.get(hash).ok_or(
                    production_error::MissingSelection2
                        .build()
                        .context(builder_error::Production2),
                )?;
                Ok::<_, BuilderError>((hash.clone(), entry.entry().clone()))
            })
            .collect::<Result<_, _>>()
            .attach()?;
        draft.verify_releases(oci).await.attach()?;
        let staged = draft.stage(oci, dirty, now).await.attach()?;
        Prepared::try_new(staged, selected, changed).attach()
    }
}

impl ProductionDraft {
    pub(crate) fn digest(&self) -> &ContentDigest {
        &self.digest
    }

    pub(crate) fn is_isolated(&self, hash: &StoreHash) -> bool {
        self.isolated.contains(hash)
    }

    /// 解除隔离前逐路径重验两种签名、完整清单及引用。共享正文和原始 NAR 只下载一次。
    async fn verify_releases<T: OciTransport + Clone>(
        &self,
        oci: &OciClient<T>,
    ) -> Result<(), BuilderError> {
        if self.isolated.is_empty() {
            return Ok(());
        }
        let still = isolated(&self.entries, &self.ledger).attach()?;
        let mut verified = HashSet::new();
        for hash in self.isolated.difference(&still) {
            let Some(entry) = self.entries.get(hash) else {
                continue;
            };
            if !present(oci, &self.key, entry).await.attach()? {
                return Err(production_error::UnverifiedManifest2
                    .build()
                    .context(builder_error::Production2));
            }
            if verified.insert(&entry.nar_digest) {
                verify_uploaded(oci, entry).await.attach()?;
            }
        }
        Ok(())
    }

    /// 发布、回收和隔离都通过生产标签一次提交。维护操作不得刷新条目保留期限。
    async fn stage<R: Replace>(
        self,
        oci: &Access<R>,
        dirty: HashSet<ShardId>,
        now: UtcDateTime,
    ) -> Result<Staged, BuilderError> {
        let Self {
            digest,
            manifest,
            key,
            mut root,
            entries,
            mut ledger,
            ..
        } = self;
        let entries = Arc::unwrap_or_clone(entries);
        ledger.history.insert(
            NarDigest::parse(digest.as_str())
                .context(core_error::Type2)
                .context(builder_error::Core2)?,
        );
        ledger.retries.retain(|_, retry| retry.active(now));
        ledger.updated = Timestamp::precise(now)
            .context(core_error::Type2)
            .context(builder_error::Core2)?;
        let LinkedIndex { entries, ledger } = LinkedIndex::seal(entries, ledger).attach()?;
        let ledger = oci.ledger(&ledger).await.context(builder_error::Oci2)?;
        let index = if dirty.is_empty() {
            // 纯续期保留根和分片原始描述符。
            oci.reuse_shards(&manifest, &ledger, now)
                .context(builder_error::Oci2)?
        } else {
            write_shards(oci, &mut root, entries, dirty, key, now)
                .await
                .attach()?;
            oci.root(&root, &ledger, now)
                .await
                .context(builder_error::Oci2)?
        };
        Staged::try_new(digest, index).attach()
    }
}

/// 普通发布替换变化分片，重建从新根写入所有分片。两者只在层完整就绪后才提交。
pub(crate) async fn write_shards<R: Metadata>(
    oci: &Access<R>,
    root: &mut CacheIndexRoot,
    entries: Entries,
    dirty: HashSet<ShardId>,
    key: PublicKey,
    now: UtcDateTime,
) -> Result<(), BuilderError> {
    root.set_publication(
        Timestamp::precise(now)
            .context(core_error::Type2)
            .context(builder_error::Core2)?,
        key,
    );
    // 先清除变化分片的旧描述，最后一条路径退出的分片不会再生成新层。
    for id in &dirty {
        root.replace_shard(ShardDescriptor::empty(*id).context(builder_error::Core2)?)
            .context(builder_error::Core2)?;
    }
    let changed = entries
        .into_iter()
        .filter(|(hash, _)| dirty.contains(&hash.shard_id()))
        .map(|(hash, entry)| (hash, Arc::unwrap_or_clone(entry).into_entry()))
        .collect();
    let changes = partition_entries_by_shard(changed);
    let updates = stream::iter(changes)
        .map(|(id, entries)| async move {
            let payload =
                ShardDataPayload::with_entries(id, entries).context(builder_error::Core2)?;
            let (digest, compressed, uncompressed) =
                oci.shard(&payload).await.context(builder_error::Oci2)?;
            ShardDescriptor::new(
                payload.shard_id,
                digest,
                compressed,
                uncompressed,
                payload.len(),
                payload
                    .compute_merkle_hash()
                    .context(builder_error::Core2)?,
            )
            .context(builder_error::Core2)
        })
        .buffer_unordered(CONCURRENCY)
        .try_collect::<Vec<_>>()
        .await
        .attach()?;
    for descriptor in updates {
        root.replace_shard(descriptor)
            .context(builder_error::Core2)?;
    }
    Ok(())
}

impl Staged {
    /// 写任务在工作流中互斥。提交前再次确认当前生产入口，防止使用过期的计划覆盖新发布。
    async fn commit<R: Replace>(&self, oci: &Access<R>) -> Result<(), BuilderError> {
        check_scheduling(oci).await.attach()?;
        let current = oci
            .manifests()
            .get_with_digest(&INDEX_TAG)
            .await
            .context(builder_error::Oci2)?;
        if current.is_none_or(|actual| actual.digest() != &self.previous) {
            return Err(production_error::ConcurrentCommit2
                .build()
                .context(builder_error::Production2));
        }
        oci.commit(CheckedIndex(&self.index, PhantomData))
            .await
            .context(builder_error::Oci2)?;
        Ok(())
    }
}

// 仅初始化重跑可在未配置信任根时核对层结构。生产读取必须指定独立的可信公钥。
pub(crate) async fn read_contents<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    manifest: &PreparedIndex,
    reference: ManifestReference<'_>,
    key: Option<&PublicKey>,
) -> Result<Contents, BuilderError> {
    let root = oci
        .indexes()
        .decode_root_manifest(manifest, reference)
        .await
        .context(builder_error::Oci2)?;
    if key.is_none() && (root.public_key.is_some() || root.total_entries() != 0) {
        return Err(production_error::MissingKey2
            .build()
            .context(builder_error::Production2));
    }
    if let Some(key) = key
        && (root.public_key.as_ref() != Some(key)
            && !(root.public_key.is_none() && root.total_entries() == 0))
    {
        return Err(production_error::WrongKey2
            .build()
            .context(builder_error::Production2));
    }
    let ledger = oci
        .retention()
        .read_ledger(manifest)
        .await
        .context(builder_error::Oci2)?;
    for proof in ledger.missing_content.values() {
        let key = key.ok_or(
            production_error::MissingKey2
                .build()
                .context(builder_error::Production2),
        )?;
        verify_signature(key, proof.fingerprint(), from_ref(proof.signature())).ok_or(
            production_error::ArchiveSignature2
                .build()
                .context(builder_error::Production2),
        )?;
    }
    let mut entries = HashMap::new();
    let nonempty = root
        .shards
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>();
    let mut shards = stream::iter(nonempty)
        .map(|shard| async move { oci.indexes().get_shard_data(&shard).await.attach() })
        .buffer_unordered(CONCURRENCY);
    while let Some(payload) = shards.try_next().await.context(builder_error::Oci2)? {
        for (hash, entry) in payload.into_entries() {
            let key = key.ok_or(
                production_error::MissingKey2
                    .build()
                    .context(builder_error::Production2),
            )?;
            let verified = verify_entry(oci, &hash, entry, key).attach()?;
            entries.insert(verified.store_hash().clone(), Arc::new(verified));
        }
    }
    drop(shards);
    let linked = LinkedIndex::read(entries, ledger).attach()?;
    Ok(Contents { root, linked })
}

async fn present<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    key: &PublicKey,
    entry: &ExportedStorePath,
) -> Result<bool, BuilderError> {
    oci.paths()
        .present(
            entry.store_hash(),
            &entry.nar_digest,
            entry.manifest_digest(),
            key,
        )
        .await
        .context(builder_error::Oci2)
}

fn verify_entry<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    hash: &StoreHash,
    entry: IndexEntry,
    key: &PublicKey,
) -> Result<ExportedStorePath, BuilderError> {
    let verified = ExportedStorePath::verify(oci, entry, key).attach()?;
    if verified.store_hash() != hash {
        return Err(production_error::EntryIdentity2
            .build()
            .context(builder_error::Production2));
    }
    Ok(verified)
}

/// 反向遍历私有及官方引用，使用访问集合处理循环和多个独立故障。
pub(crate) fn isolated(
    entries: &Entries,
    ledger: &UploadLedgerDraft,
) -> Result<HashSet<StoreHash>, BuilderError> {
    if ledger.isolated.is_empty() && ledger.unresolved.is_empty() && ledger.unverified.is_empty() {
        return Ok(HashSet::new());
    }
    let mut parents: HashMap<StoreHash, Vec<&StoreHash>> = HashMap::new();
    let private = entries.iter().map(|(h, e)| (h, &e.narinfo_meta.references));
    let official = ledger.official.iter().map(|(h, p)| (h, &p.references));
    let mut stack = ledger
        .isolated
        .keys()
        .chain(&ledger.unverified)
        .collect::<Vec<_>>();
    for (hash, refs) in private.chain(official) {
        for name in refs {
            let path = name.to_path();
            let child = name.hash().clone();
            if ledger.unresolved.contains(&path) {
                stack.push(hash);
            }
            parents.entry(child).or_default().push(hash);
        }
    }
    let mut disabled = HashSet::new();
    while let Some(hash) = stack.pop() {
        if disabled.insert(hash.clone())
            && let Some(next) = parents.remove(hash)
        {
            stack.extend(next);
        }
    }
    Ok(disabled)
}

impl LinkedIndex {
    fn read(entries: Entries, ledger: UploadLedger) -> Result<Self, BuilderError> {
        if official_closure(&entries, &ledger).attach()?.len() != ledger.official.len() {
            return Err(production_error::UnreachableEvidence2
                .build()
                .context(builder_error::Production2));
        }
        Self::bind(entries, ledger).attach()
    }

    pub(crate) fn seal(
        entries: Entries,
        mut ledger: UploadLedgerDraft,
    ) -> Result<Self, BuilderError> {
        let reachable = official_closure(&entries, &ledger).attach()?;
        ledger.official.retain(|hash, _| reachable.contains(hash));
        Self::bind(entries, ledger.finish().context(builder_error::Core2)?).attach()
    }

    fn bind(entries: Entries, ledger: UploadLedger) -> Result<Self, BuilderError> {
        if ledger
            .isolated
            .keys()
            .chain(&ledger.repaired)
            .any(|hash| !entries.contains_key(hash))
            || ledger
                .unverified
                .iter()
                .any(|hash| entries.contains_key(hash) || ledger.official.contains_key(hash))
            || ledger.uploads.len() != entries.len()
            || Some(ledger.manifests.len()) != entries.len().checked_add(ledger.retired_paths.len())
        {
            return Err(production_error::LedgerScope2
                .build()
                .context(builder_error::Production2));
        }
        let mut manifests = HashSet::new();
        let mut archives = HashMap::new();
        for (hash, entry) in &entries {
            let digest = entry.manifest_digest();
            let meta = &entry.narinfo_meta;
            let identity = (entry.file_size(), entry.nar_size, meta.nar_hash.nix32());
            if archives
                .insert(&entry.nar_digest, identity)
                .is_some_and(|prior| prior != identity)
            {
                return Err(production_error::SharedContentConflict2
                    .build()
                    .context(builder_error::Production2));
            }
            if !manifests.insert(digest)
                || meta.store_path.hash() != hash
                || !ledger.uploads.contains_key(hash)
                || ledger.retired_paths.contains_key(digest)
                || ledger.manifests.get(digest).is_none_or(|artifact| {
                    artifact.nar_digest != entry.nar_digest
                        || artifact.compressed_size != entry.compressed_size()
                })
            {
                return Err(production_error::MissingArchive2
                    .build()
                    .context(builder_error::Production2));
            }
        }
        Ok(Self { entries, ledger })
    }
}

fn resolved(path: &StorePath, entries: &Entries, proofs: &Proofs) -> bool {
    entries
        .get(path.hash())
        .is_some_and(|e| &e.narinfo_meta.store_path == path)
        || proofs
            .get(path.hash())
            .is_some_and(|p| &p.store_path == path)
}

// 覆盖每条私有边和可达的官方边。完整路径必须逐边检查，只有遍历子图时才按哈希去重。
fn official_closure(
    entries: &Entries,
    ledger: &UploadLedgerDraft,
) -> Result<HashSet<StoreHash>, BuilderError> {
    let proofs = &ledger.official;
    let mut visited = HashSet::new();
    let mut pending = entries
        .values()
        .map(|entry| entry.narinfo_meta.references.as_slice())
        .collect::<Vec<_>>();
    while let Some(references) = pending.pop() {
        for reference in references {
            let path = reference.to_path();
            let hash = reference.hash().clone();
            if ledger.unresolved.contains(&path) && !resolved(&path, entries, proofs) {
                // 缺边在 isolated 中逐条传播，未登记为缺边的可读子图仍须完整复验。
                continue;
            }
            if let Some(dep) = entries.get(&hash) {
                if dep.narinfo_meta.store_path != path {
                    return Err(production_error::PrivatePath2
                        .build()
                        .context(builder_error::Production2));
                }
                continue;
            }
            let proof = proofs.get(&hash).ok_or(
                production_error::MissingDependency2
                    .build()
                    .context(builder_error::Production2),
            )?;
            let verified = proof.verify().ok_or_else(|| {
                production_error::DependencySignature2
                    .build()
                    .context(builder_error::Production2)
            })?;
            if verified.path() != &path || verified.content().hash() != &hash {
                return Err(production_error::OfficialPath2
                    .build()
                    .context(builder_error::Production2));
            }
            if visited.insert(hash.clone()) {
                pending.push(verified.references());
            }
        }
    }
    Ok(visited)
}

#[cfg(feature = "test-ghcr")]
use {
    crate::{fixtures, options::SigningKeyArgs},
    nixcache_core::SystemArch,
    nixcache_ghcr::roles::Upload,
};

#[cfg(feature = "test-ghcr")]
pub(crate) async fn fixture(
    oci: &Access<Publish>,
    uploader: &Access<Upload>,
    signing: &SigningKeyArgs,
    public_key: &PublicKey,
    system: Option<SystemArch>,
    paths: Vec<StorePath>,
    prepare_only: bool,
) -> Result<(), BuilderError> {
    use crate::{
        nix::{NixCli, ParallelExportConfig, ParallelExporter, official, signing::PathSigner},
        receipt::content,
        validation::export_error,
    };

    let signing_key_file = signing.resolve_signing_key_file();
    if let Some(path) = &signing_key_file
        && PathSigner::load(path).await.attach()?.public_key() != public_key
    {
        return Err(production_error::SigningKey2
            .build()
            .context(builder_error::Production2));
    }
    let key = public_key.to_owned();
    check_scheduling(oci).await.attach()?;
    let snapshot = Production::load(oci, &key, None).await.attach()?;
    let mut observed = HashSet::new();
    let mut added = Vec::new();
    let mut official = Vec::new();
    // Nix 无法对相互引用的整组路径拓扑排序，隔离测试逐条取证后统一提交。
    for path in paths {
        let item = NixCli
            .local_path_infos(&[path])
            .await
            .attach()?
            .pop()
            .ok_or(
                production_error::MissingFixture2
                    .build()
                    .context(builder_error::Production2),
            )?;
        let hash = item.path.hash().clone();
        if let Some(entry) = snapshot.entries.get(&hash) {
            if entry.content() != content(&item) {
                return Err(production_error::FixtureConflict2
                    .build()
                    .context(builder_error::Production2));
            }
        } else if let Some(proof) = official::evidence(&item, &key)
            .await
            .context(export_error::Official2)
            .context(builder_error::Export2)?
        {
            official.push(proof);
            continue;
        } else {
            added.push(item);
        }
        observed.insert(hash);
    }
    let mut config = ParallelExportConfig::try_new(
        system
            .map_or_else(SystemArch::detect_current, Ok)
            .context(core_error::Type2)
            .context(builder_error::Core2)?,
        signing_key_file,
    )
    .context(builder_error::Export2)?;
    config.strict = true;
    let report = ParallelExporter::export_and_upload_paths_with_preinfo(&added, uploader, &config)
        .await
        .attach()?;
    let plan = snapshot
        .prepare(oci, report.into_successful(), &observed, official)
        .await
        .attach()?;
    if !prepare_only {
        plan.staged.commit(oci).await.attach()?;
    }
    Ok(())
}
