//! 全局生产快照。所有读取和后续写入都以同一份已提交的 OCI 清单为准。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Deref,
    slice::from_ref,
    sync::Arc,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{
    CacheIndexRoot, FrozenAt, IndexEntry, NarDigest, ShardDataPayload, ShardDescriptor, StoreHash,
    UploadLedger, UploadLedgerDraft,
    json::from_str,
    metadata::OfficialEvidence,
    partition_entries_by_shard,
    retention::{Isolation, ManagedArchive},
    signature::{nix32, verify_signature},
    timestamp::{parse, precise_offset},
    validate_store_path,
};
use nixcache_ghcr::{
    CacheLayerMediaType::{RootIndexV10Zstd, ShardDataV10Zstd},
    ContentDigest,
    DescriptorMediaType::{Cache, Ledger},
    EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE, OciClient, OciImageManifest, OciReadLimits,
    OciTransport,
};
use serde::{Deserialize, Serialize};
use time::UtcDateTime;

use crate::{
    BuilderError,
    init::check_scheduling,
    nix::exporter::ExportedStorePath,
    options::DEFAULT_BASELINE_TAG as TAG,
    round::{Plan, unique_set},
    snapshot::archives::verify_uploaded,
    validation::ProductionError,
};

// 索引层并发占用默认 OCI 缓冲读取额度的一半，其余名额供并行读取使用。
const CONCURRENCY: usize = 8;

pub(crate) type Proofs = BTreeMap<StoreHash, OfficialEvidence>;
pub(crate) type Entries = HashMap<StoreHash, Arc<IndexEntry>>;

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
    digest: String,
    manifest: OciImageManifest,
    key: String,
    root: CacheIndexRoot,
    pub(crate) entries: Arc<Entries>,
    pub(crate) ledger: UploadLedgerDraft,
    isolated: HashSet<StoreHash>,
}

/// 未对外提供反序列化入口。维护操作只能提交由当前生产草稿生成的清单。
#[must_use]
#[derive(Serialize)]
pub(crate) struct Staged {
    previous: ContentDigest,
    body: String,
    digest: ContentDigest,
    frozen_at: FrozenAt,
    #[serde(skip)]
    manifest: OciImageManifest,
    #[serde(skip)]
    created: UtcDateTime,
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

// OCI 的创建时间与账本更新时间均由同一个冻结时刻生成。
const CREATED: &str = "org.opencontainers.image.created";

impl Staged {
    fn try_new(previous: ContentDigest, body: String) -> Result<Self, BuilderError> {
        let digest = ContentDigest::from_bytes(body.as_bytes());
        let manifest: OciImageManifest = from_str(&body)?;
        manifest.validate_for(&OciReadLimits::default(), TAG)?;
        let notes = manifest
            .annotations
            .as_ref()
            .ok_or(ProductionError::PlanManifest)?;
        let created = notes
            .get(CREATED)
            .and_then(|date| parse(date))
            .ok_or(ProductionError::PlanManifest)?;
        let [root, ledger, shards @ ..] = manifest.layers.as_slice() else {
            return Err(ProductionError::PlanManifest.into());
        };
        if digest == previous
            || notes.get("org.nixos.nixcache.managed").map(String::as_str)
                != Some("global-index-v10")
            || manifest.config.size != EMPTY_CONFIG_SIZE
            || manifest.config.digest.as_str() != EMPTY_CONFIG_DIGEST
            || root.media_type != Cache(RootIndexV10Zstd)
            || ledger.media_type != Ledger
            || shards
                .iter()
                .any(|s| s.media_type != Cache(ShardDataV10Zstd))
            || manifest.layers.iter().any(|layer| layer.size == 0)
        {
            return Err(ProductionError::PlanManifest.into());
        }
        Ok(Self {
            previous,
            body,
            digest,
            frozen_at: created.unix_timestamp().try_into()?,
            manifest,
            created,
        })
    }

    pub(crate) fn digest(&self) -> &ContentDigest {
        &self.digest
    }
}

impl TryFrom<PreparedWire> for Prepared {
    type Error = BuilderError;
    fn try_from(wire: PreparedWire) -> Result<Self, Self::Error> {
        let staged = Staged::try_new(wire.previous, wire.body)?;
        if staged.digest != wire.digest || staged.frozen_at != wire.frozen_at {
            return Err(ProductionError::PlanManifest.into());
        }
        Self::try_new(staged, wire.selected, wire.changed)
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
                entry.store_hash().as_ref() != Some(hash)
                    || entry.manifest.is_none()
                    || entry.narinfo_meta.file_size.is_none_or(|size| size == 0)
            })
        {
            return Err(ProductionError::PlanSelection.into());
        }
        Ok(Self {
            staged,
            selected,
            changed,
        })
    }

    pub(crate) fn frozen_at(&self) -> UtcDateTime {
        self.staged.created
    }
    pub(crate) fn digest(&self) -> &ContentDigest {
        self.staged.digest()
    }
    pub(crate) fn body(&self) -> &str {
        &self.staged.body
    }
    pub(crate) fn selected(&self) -> &BTreeMap<StoreHash, IndexEntry> {
        &self.selected
    }
    pub(crate) fn changed(&self) -> &BTreeSet<StoreHash> {
        &self.changed
    }

    fn check_contents(
        &self,
        entries: &Entries,
        ledger: &UploadLedgerDraft,
    ) -> Result<(), BuilderError> {
        let previous = NarDigest::parse(self.staged.previous.as_str())?;
        if !ledger.history.contains(&previous)
            || parse(&ledger.updated) != Some(self.staged.created)
        {
            return Err(ProductionError::PlanManifest.into());
        }
        let hidden = isolated(entries, ledger)?;
        if self.selected.iter().any(|(hash, entry)| {
            hidden.contains(hash) || entries.get(hash).map(AsRef::as_ref) != Some(entry)
        }) {
            return Err(ProductionError::PlanSelection.into());
        }
        Ok(())
    }
    pub(crate) fn check_published(&self, published: &Production) -> Result<(), BuilderError> {
        if published.digest() != self.digest().as_str() {
            return Err(ProductionError::PlanManifest.into());
        }
        self.check_contents(&published.entries, &published.ledger)
    }
}

/// 只有已核对原始回执、范围和调用身份的计划才可提交；重读冻结清单中的不可变层。
pub(crate) async fn commit_plan<T: OciTransport + Clone>(
    plan: &Plan<'_>,
    oci: &OciClient<T>,
) -> Result<(), BuilderError> {
    let prepared = plan.prepared();
    let (_, entries, ledger) = read_contents(
        oci,
        &prepared.staged.manifest,
        prepared.digest().as_str(),
        Some(plan.key()),
    )
    .await?;
    prepared.check_contents(&entries, &ledger)?;
    prepared.staged.commit(oci).await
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
    /// 信任根来自调用方。即使索引为空，曾发布过的包也不能自行更换签名密钥。
    pub(crate) async fn load<T: OciTransport + Clone>(
        oci: &OciClient<T>,
        key: &str,
        digest: Option<&ContentDigest>,
    ) -> Result<Self, BuilderError> {
        let reference = digest.map_or(TAG, ContentDigest::as_str);
        let indexes = oci.indexes();
        let (manifest, digest) = indexes
            .get_image_manifest(reference)
            .await?
            .ok_or(BuilderError::Production(ProductionError::MissingSnapshot))?;
        let (root, entries, ledger) = read_contents(oci, &manifest, reference, Some(key)).await?;
        let mut ledger = ledger.into_draft();
        // 清单摘要依赖账本字节，只能在回读时绑定。后续替换生产入口时保留首次提交的摘要。
        for (at, source) in &mut ledger.pending_commits {
            match source {
                None if *at == ledger.updated => *source = Some(NarDigest::parse(&digest)?),
                Some(prior) if ledger.history.contains(prior) => {}
                _ => return Err(BuilderError::Production(ProductionError::RenewalMismatch)),
            }
        }
        Ok(Self(ProductionDraft {
            digest,
            manifest,
            root,
            key: key.into(),
            isolated: isolated(&entries, &ledger)?,
            entries: Arc::new(entries),
            ledger,
        }))
    }

    pub(crate) fn into_draft(self) -> ProductionDraft {
        self.0
    }

    pub(crate) fn into_views(self) -> (Arc<Entries>, Proofs, HashSet<StoreHash>) {
        let mut draft = self.0;
        if !draft.isolated.is_empty() {
            Arc::make_mut(&mut draft.entries).retain(|hash, _| !draft.isolated.contains(hash));
        }
        // 构建仍需区分官方依赖与故障私有项。代理按隔离集合拒绝两者的读取和回源。
        (draft.entries, draft.ledger.official, draft.isolated)
    }

    /// 接受已核准范围内的上传和续期集合。现有压缩归档仍有效时优先复用。
    pub(crate) async fn prepare<T: OciTransport + Clone>(
        self,
        oci: &OciClient<T>,
        uploads: Vec<ExportedStorePath>,
        observed: &HashSet<StoreHash>,
        official: Vec<OfficialEvidence>,
    ) -> Result<Prepared, BuilderError> {
        check_scheduling(oci).await?;
        let mut draft = self.into_draft();
        let entries = Arc::make_mut(&mut draft.entries);
        let key = &draft.key;
        let ledger = &mut draft.ledger;
        let mut dirty = HashSet::new();
        let mut changed = BTreeSet::new();
        let mut restored = HashSet::new();
        for uploaded in uploads {
            let hash = uploaded.store_hash().clone();
            let manifest_digest = uploaded.manifest_digest().clone();
            let file_size = uploaded.file_size();
            let mut entry = uploaded.into_entry();
            // 导出或回执取证后仍需按本次发布的目标包和信任根确认。
            verify_entry(oci, &hash, &entry, key)?;
            if !observed.contains(&hash) {
                return Err(BuilderError::Production(ProductionError::UploadMismatch));
            }
            if let Some(proof) = ledger.missing_content.remove(&hash)
                && entry.fingerprint().as_ref() != Some(&proof.fingerprint)
            {
                return Err(BuilderError::Production(ProductionError::RepairConflict));
            }
            if let Some(existing) = entries.get(&hash) {
                if existing.fingerprint() != entry.fingerprint() {
                    return Err(BuilderError::Production(ProductionError::ContentConflict));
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
                let old = existing
                    .manifest
                    .as_ref()
                    .ok_or(BuilderError::Production(ProductionError::MissingManifest))?;
                ledger
                    .retired_paths
                    .insert(old.digest.clone(), existing.narinfo_meta.store_path.clone());
            }
            let artifact = ManagedArchive::try_new(entry.nar_digest.clone(), file_size)?;
            if ledger
                .manifests
                .insert(manifest_digest.clone(), artifact.clone())
                .is_some_and(|old| old != artifact)
            {
                return Err(BuilderError::Production(
                    ProductionError::SharedArchiveConflict,
                ));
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
                    if present(oci, key, hash, entry).await? {
                        ledger.isolated.remove(hash);
                        ledger.repaired.insert(hash.clone());
                    } else {
                        ledger.isolated.insert(hash.clone(), Isolation::Manifest);
                    }
                }
            }
        }
        for proof in official {
            let (hash, message) = proof
                .verify()
                .ok_or(BuilderError::Production(ProductionError::OfficialSignature))?;
            if ledger.unverified.contains(&hash) {
                return Err(BuilderError::Production(ProductionError::UnverifiedPrivate));
            }
            if let Some(old) = ledger.official.insert(hash, proof)
                && old.verify().is_none_or(|(_, prior)| prior != message)
            {
                return Err(BuilderError::Production(ProductionError::OfficialConflict));
            }
        }
        // 两平台可能分别上传、免传同一路径。沿用经核实的私有项前先核对两个指纹。
        for hash in entries.keys() {
            if let Some(proof) = ledger.official.remove(hash)
                && proof
                    .verify()
                    .is_none_or(|(_, message)| entries[hash].fingerprint() != Some(message))
            {
                return Err(BuilderError::Production(ProductionError::PrivateConflict));
            }
        }
        ledger
            .unresolved
            .retain(|path| !resolved(path, entries, &ledger.official));
        let required = official_closure(entries, ledger)?;
        ledger.official.retain(|hash, _| required.contains(hash));
        let hidden = isolated(entries, ledger)?;
        if observed.iter().any(|hash| hidden.contains(hash)) {
            return Err(BuilderError::Production(ProductionError::Quarantined));
        }
        for hash in observed {
            if ledger.repaired.remove(hash) {
                changed.insert(hash.clone());
            }
        }
        let now = publication_time();
        ledger.refresh_closure(
            entries.iter().map(|(hash, entry)| (hash, entry.as_ref())),
            observed,
            now,
        )?;
        ledger.track_publication();
        let selected = observed
            .iter()
            .map(|hash| {
                let entry = entries
                    .get(hash)
                    .ok_or(BuilderError::Production(ProductionError::MissingSelection))?;
                Ok::<_, BuilderError>((hash.clone(), entry.as_ref().clone()))
            })
            .collect::<Result<_, _>>()?;
        draft.verify_releases(oci).await?;
        let staged = draft.stage(oci, dirty, now).await?;
        Prepared::try_new(staged, selected, changed)
    }
}

impl ProductionDraft {
    pub(crate) fn digest(&self) -> &str {
        &self.digest
    }

    pub(crate) fn is_isolated(&self, hash: &StoreHash) -> bool {
        self.isolated.contains(hash)
    }

    /// 解除隔离前逐路径重验两种签名、完整清单及引用。共享正文和原始 NAR 只下载一次。
    pub(crate) async fn verify_releases<T: OciTransport + Clone>(
        &self,
        oci: &OciClient<T>,
    ) -> Result<(), BuilderError> {
        if self.isolated.is_empty() {
            return Ok(());
        }
        let still = isolated(&self.entries, &self.ledger)?;
        let mut verified = HashSet::new();
        for hash in self.isolated.difference(&still) {
            let Some(entry) = self.entries.get(hash) else {
                continue;
            };
            if !present(oci, &self.key, hash, entry).await? {
                return Err(BuilderError::Production(
                    ProductionError::UnverifiedManifest,
                ));
            }
            if verified.insert(&entry.nar_digest) {
                verify_uploaded(oci, entry).await?;
            }
        }
        Ok(())
    }

    /// 发布、回收和隔离都通过生产标签一次提交。维护操作不得刷新条目保留期限。
    pub(crate) async fn stage<T: OciTransport + Clone>(
        self,
        oci: &OciClient<T>,
        dirty: HashSet<u16>,
        now: UtcDateTime,
    ) -> Result<Staged, BuilderError> {
        let Self {
            digest,
            mut manifest,
            key,
            mut root,
            entries,
            mut ledger,
            ..
        } = self;
        let entries = Arc::unwrap_or_clone(entries);
        let required = official_closure(&entries, &ledger)?;
        ledger.official.retain(|hash, _| required.contains(hash));
        check_ledger_and_references(&ledger, &entries)?;
        ledger.history.insert(NarDigest::parse(&digest)?);
        ledger.retries.retain(|_, retry| retry.active(now));
        ledger.updated = precise_offset(now);
        let ledger = oci.retention().write_ledger(&ledger.finish()?).await?;
        if dirty.is_empty() {
            // 纯续期保留根和分片原始描述符。
            manifest.layers[1] = ledger;
        } else {
            write_shards(oci, &mut root, entries, dirty, key, now).await?;
            manifest = from_str(&oci.indexes().prepare(TAG, &root, &ledger).await?)?;
        }
        manifest
            .annotations
            .get_or_insert_default()
            .insert(CREATED.into(), precise_offset(now));
        Staged::try_new(ContentDigest::parse(&digest)?, manifest.to_json_string()?)
    }
}

/// 普通发布替换变化分片，重建从新根写入所有分片。两者只在层完整就绪后才提交。
pub(crate) async fn write_shards<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    root: &mut CacheIndexRoot,
    entries: Entries,
    dirty: HashSet<u16>,
    key: String,
    now: UtcDateTime,
) -> Result<(), BuilderError> {
    // 先清除变化分片的旧描述，最后一条路径退出的分片不会再生成新层。
    for id in &dirty {
        root.replace_shard(ShardDescriptor::empty(*id)?)?;
    }
    let changed = entries
        .into_iter()
        .filter(|(hash, _)| dirty.contains(&hash.shard_id()))
        .map(|(hash, entry)| (hash, Arc::unwrap_or_clone(entry)))
        .collect();
    let changes = partition_entries_by_shard(changed);
    let updates = stream::iter(changes)
        .map(|(id, entries)| async move {
            let payload = ShardDataPayload::with_entries(id, entries)?;
            let (digest, compressed, uncompressed) =
                oci.indexes().push_shard_data(&payload).await?;
            Ok::<_, BuilderError>(ShardDescriptor::new(
                payload.shard_id,
                digest,
                compressed,
                uncompressed,
                payload.len(),
                payload.compute_merkle_hash()?,
            )?)
        })
        .buffer_unordered(CONCURRENCY)
        .try_collect::<Vec<_>>()
        .await?;
    for descriptor in updates {
        root.replace_shard(descriptor)?;
    }
    root.set_publication(precise_offset(now), key)?;
    Ok(())
}

impl Staged {
    /// 写任务在工作流中互斥。提交前再次确认当前生产入口，防止使用过期的计划覆盖新发布。
    pub(crate) async fn commit<T: OciTransport + Clone>(
        &self,
        oci: &OciClient<T>,
    ) -> Result<(), BuilderError> {
        check_scheduling(oci).await?;
        let current = oci.manifests().get_with_digest(TAG).await?;
        if current.is_none_or(|(_, digest)| digest != self.previous.as_str()) {
            return Err(BuilderError::Production(ProductionError::ConcurrentCommit));
        }
        oci.indexes().commit_prepared(TAG, &self.body).await?;
        Ok(())
    }
}

// 仅初始化重跑可在未配置信任根时核对层结构。生产读取必须指定独立的可信公钥。
pub(crate) async fn read_contents<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    manifest: &OciImageManifest,
    reference: &str,
    key: Option<&str>,
) -> Result<(CacheIndexRoot, Entries, UploadLedger), BuilderError> {
    let root = oci
        .indexes()
        .decode_root_manifest(manifest, reference)
        .await?;
    if key.is_none() && (!root.public_key.is_empty() || root.total_entries() != 0) {
        return Err(BuilderError::Production(ProductionError::MissingKey));
    }
    if let Some(key) = key
        && (key.is_empty()
            || root.public_key != key && !(root.public_key.is_empty() && root.total_entries() == 0))
    {
        return Err(BuilderError::Production(ProductionError::WrongKey));
    }
    let ledger = oci
        .retention()
        .read_ledger(manifest)
        .await?
        .ok_or(BuilderError::Production(ProductionError::MissingLedger))?;
    for proof in ledger.missing_content.values() {
        let key = key.ok_or(BuilderError::Production(ProductionError::MissingArchiveKey))?;
        verify_signature(key, &proof.fingerprint, from_ref(&proof.signature))
            .ok_or(BuilderError::Production(ProductionError::ArchiveSignature))?;
    }
    let mut entries = HashMap::new();
    let nonempty = root
        .shards
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>();
    let mut shards = stream::iter(nonempty)
        .map(|shard| async move { oci.indexes().get_shard_data(&shard).await })
        .buffer_unordered(CONCURRENCY);
    while let Some(payload) = shards.try_next().await? {
        for (hash, entry) in payload.into_entries() {
            let key = key.ok_or(BuilderError::Production(ProductionError::MissingShardKey))?;
            verify_entry(oci, &hash, &entry, key)?;
            entries.insert(hash, Arc::new(entry));
        }
    }
    drop(shards);
    check_ledger_and_references(&ledger, &entries)?;
    Ok((root, entries, ledger))
}

async fn present<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    key: &str,
    hash: &StoreHash,
    entry: &IndexEntry,
) -> Result<bool, BuilderError> {
    let proof = entry
        .manifest
        .as_ref()
        .ok_or(BuilderError::Production(ProductionError::ManifestIdentity))?;
    Ok(oci
        .paths()
        .present(hash, &entry.nar_digest, &proof.digest, key)
        .await?)
}

fn verify_entry<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    hash: &StoreHash,
    entry: &IndexEntry,
    key: &str,
) -> Result<(), BuilderError> {
    if oci.paths().verify(entry, key)? != *hash {
        return Err(BuilderError::Production(ProductionError::EntryIdentity));
    }
    Ok(())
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
            let path = format!("/nix/store/{name}");
            let child = validate_store_path(&path)?;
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

pub(crate) fn check_ledger_and_references(
    ledger: &UploadLedgerDraft,
    entries: &Entries,
) -> Result<(), BuilderError> {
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
        || ledger.manifests.len() != entries.len() + ledger.retired_paths.len()
    {
        return Err(BuilderError::Production(ProductionError::LedgerScope));
    }
    let mut archives = HashMap::new();
    for (hash, entry) in entries {
        let proof = entry.manifest.as_ref().ok_or(BuilderError::Production(
            ProductionError::MissingPathManifest,
        ))?;
        let meta = &entry.narinfo_meta;
        let identity = (meta.file_size, entry.nar_size, nix32(&meta.nar_hash));
        if archives
            .insert(&entry.nar_digest, identity.clone())
            .is_some_and(|prior| prior != identity)
        {
            return Err(BuilderError::Production(
                ProductionError::SharedContentConflict,
            ));
        }
        if !ledger.uploads.contains_key(hash)
            || ledger.retired_paths.contains_key(&proof.digest)
            || ledger.manifests.get(&proof.digest).is_none_or(|artifact| {
                artifact.nar_digest != entry.nar_digest
                    || Some(artifact.compressed_size) != meta.file_size
            })
        {
            return Err(BuilderError::Production(ProductionError::MissingArchive));
        }
    }
    if official_closure(entries, ledger)?.len() != ledger.official.len() {
        return Err(BuilderError::Production(
            ProductionError::UnreachableEvidence,
        ));
    }
    Ok(())
}

fn resolved(path: &str, entries: &Entries, proofs: &Proofs) -> bool {
    let Ok(hash) = validate_store_path(path) else {
        return false;
    };
    entries
        .get(&hash)
        .is_some_and(|e| e.narinfo_meta.store_path == path)
        || proofs.get(&hash).is_some_and(|p| p.store_path == path)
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
        .map(|entry| &entry.narinfo_meta.references)
        .collect::<Vec<_>>();
    while let Some(references) = pending.pop() {
        for reference in references {
            let path = format!("/nix/store/{reference}");
            let hash = validate_store_path(&path)?;
            if ledger.unresolved.contains(&path) && !resolved(&path, entries, proofs) {
                // 缺边在 isolated 中逐条传播，未登记为缺边的可读子图仍须完整复验。
                continue;
            }
            if let Some(dep) = entries.get(&hash) {
                if dep.narinfo_meta.store_path != path {
                    return Err(BuilderError::Production(ProductionError::PrivatePath));
                }
                continue;
            }
            let proof = proofs
                .get(&hash)
                .ok_or(BuilderError::Production(ProductionError::MissingDependency))?;
            if proof.store_path != path {
                return Err(BuilderError::Production(ProductionError::OfficialPath));
            }
            if visited.insert(hash.clone()) {
                if proof.verify().is_none_or(|(key, _)| key != hash) {
                    return Err(BuilderError::Production(
                        ProductionError::DependencySignature,
                    ));
                }
                pending.push(&proof.references);
            }
        }
    }
    Ok(visited)
}

#[cfg(feature = "test-ghcr")]
use {
    crate::{fixtures, options::SigningKeyArgs},
    nixcache_core::SystemArch,
    nixcache_ghcr::ReqwestTransport,
};

#[cfg(feature = "test-ghcr")]
pub async fn fixture(
    oci: &OciClient<ReqwestTransport>,
    signing: &SigningKeyArgs,
    public_key: &str,
    system: Option<&str>,
    paths: Vec<String>,
    prepare_only: bool,
) -> Result<(), BuilderError> {
    use crate::{
        nix::{NixCli, ParallelExportConfig, ParallelExporter, official, signing::PathSigner},
        receipt::content,
    };

    let signing_key_file = signing.resolve_signing_key_file();
    if let Some(path) = &signing_key_file
        && PathSigner::load(path).await?.public_key() != public_key
    {
        return Err(BuilderError::Production(ProductionError::SigningKey));
    }
    let key = public_key.to_owned();
    check_scheduling(oci).await?;
    let snapshot = Production::load(oci, &key, None).await?;
    let mut observed = HashSet::new();
    let mut added = Vec::new();
    let mut official = Vec::new();
    // Nix 无法对相互引用的整组路径拓扑排序，隔离测试逐条取证后统一提交。
    for path in paths {
        let item = NixCli
            .local_path_infos(&[path])
            .await?
            .pop()
            .ok_or(BuilderError::Production(ProductionError::MissingFixture))?;
        let hash = validate_store_path(&item.path)?;
        if let Some(entry) = snapshot.entries.get(&hash) {
            if entry.fingerprint() != Some(content(&item)?) {
                return Err(BuilderError::Production(ProductionError::FixtureConflict));
            }
        } else if let Some(proof) = official::evidence(&item, &key).await {
            official.push(proof);
            continue;
        } else {
            added.push(item);
        }
        observed.insert(hash);
    }
    let mut config = ParallelExportConfig::try_new(
        system.map_or_else(SystemArch::detect_current, SystemArch::parse_strict)?,
        signing_key_file,
    )?;
    config.strict = true;
    let report =
        ParallelExporter::export_and_upload_paths_with_preinfo(&added, oci, &config).await?;
    let plan = snapshot
        .prepare(oci, report.into_successful(), &observed, official)
        .await?;
    if !prepare_only {
        plan.staged.commit(oci).await?;
    }
    Ok(())
}
