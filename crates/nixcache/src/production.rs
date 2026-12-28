//! 全局生产快照。所有读取和后续写入都以同一份已提交的 OCI 清单为准。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{
    CacheIndexRoot, IndexEntry, ShardDataPayload, ShardDescriptor, StoreHash, UploadLedger,
    metadata::OfficialEvidence, partition_entries_by_shard, retention::ManagedArchive,
    signature::nix32, timestamp::precise_offset, validate_store_path,
};
use nixcache_ghcr::{ContentDigest, OciClient, OciImageManifest, OciTransport};
use serde::{Deserialize, Serialize};
use time::UtcDateTime;

use crate::{
    BuilderError, init::check_private_package, nix::exporter::ExportedStorePath,
    options::DEFAULT_BASELINE_TAG as TAG, retention::invalid,
};

// 索引层并发占用默认 OCI 缓冲读取额度的一半，其余名额供并行读取使用。
const CONCURRENCY: usize = 8;

pub(crate) type Proofs = BTreeMap<StoreHash, OfficialEvidence>;
pub(crate) type Entries = HashMap<StoreHash, Arc<IndexEntry>>;

pub(crate) struct Production {
    digest: String,
    manifest: OciImageManifest,
    key: String,
    root: CacheIndexRoot,
    pub(crate) entries: Arc<Entries>,
    ledger: UploadLedger,
}

/// 计划与验收快照持有同一份生产清单，不在提交或重试时重选归档。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prepared {
    pub(crate) previous: String,
    pub(crate) body: String,
    pub(crate) digest: String,
    pub(crate) frozen_at: i64,
    pub(crate) selected: BTreeMap<StoreHash, IndexEntry>,
    pub(crate) changed: BTreeSet<StoreHash>,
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
            .ok_or_else(|| invalid("缺少指定生产快照，请核实访问权限和包状态"))?;
        let (root, entries, ledger) = read_contents(oci, &manifest, reference, Some(key)).await?;
        Ok(Self {
            digest,
            manifest,
            root,
            key: key.into(),
            entries: Arc::new(entries),
            ledger,
        })
    }

    pub(crate) fn digest(&self) -> &str {
        &self.digest
    }

    pub(crate) fn into_views(self) -> (Arc<Entries>, Proofs) {
        (self.entries, self.ledger.official)
    }

    /// 接受已核准范围内的上传和续期集合。旧版压缩归档仍有效时沿用该版本。
    pub(crate) async fn prepare<T: OciTransport + Clone>(
        self,
        oci: &OciClient<T>,
        uploads: Vec<ExportedStorePath>,
        observed: &HashSet<StoreHash>,
        official: Vec<OfficialEvidence>,
    ) -> Result<Prepared, BuilderError> {
        check_private_package(oci).await?;
        let Self {
            digest,
            mut manifest,
            key,
            mut root,
            entries,
            mut ledger,
        } = self;
        let mut entries = Arc::unwrap_or_clone(entries);
        let mut dirty = HashSet::new();
        let mut changed = BTreeSet::new();
        for uploaded in uploads {
            let hash = uploaded.store_hash;
            let entry = uploaded.index_entry;
            verify_entry(oci, &hash, &entry, &key)?;
            if !observed.contains(&hash)
                || entry.narinfo_meta.file_size != Some(uploaded.file_size)
                || entry
                    .manifest
                    .as_ref()
                    .is_none_or(|m| m.digest != uploaded.manifest_digest)
            {
                return Err(invalid("上传范围、清单或压缩大小不符"));
            }
            if let Some(existing) = entries.get(&hash) {
                if existing.fingerprint() != entry.fingerprint() {
                    return Err(invalid("同一路径的原始内容或引用冲突"));
                }
                continue;
            }
            let artifact = ManagedArchive {
                nar_digest: entry.nar_digest.clone(),
                compressed_size: uploaded.file_size,
            };
            if ledger
                .manifests
                .insert(uploaded.manifest_digest.clone(), artifact.clone())
                .is_some_and(|old| old != artifact)
            {
                return Err(invalid("共享归档身份冲突"));
            }
            ledger.retired_paths.remove(&uploaded.manifest_digest);
            dirty.insert(hash.shard_id());
            changed.insert(hash.clone());
            entries.insert(hash, Arc::new(entry));
        }

        for proof in official {
            let (hash, message) = proof.verify().ok_or_else(|| invalid("官方签名失效"))?;
            if let Some(old) = ledger.official.insert(hash, proof)
                && old.verify().is_none_or(|(_, prior)| prior != message)
            {
                return Err(invalid("官方路径原始内容或引用冲突"));
            }
        }
        // 两平台可能分别上传、免传同一路径。沿用经核实的私有项前先核对两个指纹。
        for hash in entries.keys() {
            if let Some(proof) = ledger.official.remove(hash)
                && proof
                    .verify()
                    .is_none_or(|(_, message)| entries[hash].fingerprint() != Some(message))
            {
                return Err(invalid("私有与官方路径的原始内容或引用冲突"));
            }
        }
        let required = official_closure(&entries, &ledger.official)?;
        ledger.official.retain(|hash, _| required.contains(hash));
        let now = UtcDateTime::now();
        ledger.refresh_closure(
            entries.iter().map(|(hash, entry)| (hash, entry.as_ref())),
            observed,
            now,
        )?;
        check_ledger_and_references(&ledger, &entries)?;
        let selected = observed
            .iter()
            .map(|hash| {
                let entry = entries
                    .get(hash)
                    .ok_or_else(|| invalid("续期路径缺少已选归档"))?;
                Ok::<_, BuilderError>((hash.clone(), entry.as_ref().clone()))
            })
            .collect::<Result<_, _>>()?;
        let ledger = oci.retention().write_ledger(&ledger).await?;
        let body = if dirty.is_empty() {
            // 保留原始描述符，纯续期不会因编码器或压缩实现更新而重写任何索引层。
            manifest.layers[1] = ledger;
            if let Some(notes) = &mut manifest.annotations {
                notes.insert(
                    "org.opencontainers.image.created".into(),
                    precise_offset(now),
                );
            }
            manifest.to_json_string()?
        } else {
            // 只为本轮有新增路径的分片重新编码，避免复制未变化的签名及引用。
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
                let id = usize::from(descriptor.shard_id);
                root.shards[id] = descriptor;
            }
            root.recalculate_merkle_root()?;
            root.generated = precise_offset(now);
            root.public_key = key;
            oci.indexes().prepare(TAG, &root, &ledger).await?
        };
        Ok(Prepared {
            previous: digest,
            digest: ContentDigest::from_bytes(body.as_bytes()).to_string(),
            frozen_at: now.unix_timestamp(),
            selected,
            changed,
            body,
        })
    }
}

impl Prepared {
    /// 写任务在工作流中互斥。提交前再次确认当前生产入口，防止使用过期的计划覆盖新发布。
    pub(crate) async fn commit<T: OciTransport + Clone>(
        &self,
        oci: &OciClient<T>,
    ) -> Result<(), BuilderError> {
        check_private_package(oci).await?;
        let current = oci.manifests().get_with_digest(TAG).await?;
        if current.is_none_or(|(_, digest)| digest != self.previous) {
            return Err(invalid("生产快照已改变，拒绝覆盖"));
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
    if let Some(key) = key
        && (key.is_empty()
            || root.public_key != key && !(root.public_key.is_empty() && root.total_entries() == 0))
    {
        return Err(invalid("生产索引签名公钥不符"));
    }
    let ledger = oci
        .retention()
        .read_ledger(manifest)
        .await?
        .ok_or_else(|| invalid("缺少上传时间账本"))?;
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
        for (hash, entry) in payload.entries {
            if let Some(key) = key {
                verify_entry(oci, &hash, &entry, key)?;
            }
            entries.insert(hash, Arc::new(entry));
        }
    }
    drop(shards);
    check_ledger_and_references(&ledger, &entries)?;
    Ok((root, entries, ledger))
}

fn verify_entry<T: OciTransport + Clone>(
    oci: &OciClient<T>,
    hash: &StoreHash,
    entry: &IndexEntry,
    key: &str,
) -> Result<(), BuilderError> {
    if oci.paths().verify(entry, key)? != *hash {
        return Err(invalid("生产条目的签名、路径或压缩身份不符"));
    }
    Ok(())
}

fn check_ledger_and_references(
    ledger: &UploadLedger,
    entries: &Entries,
) -> Result<(), BuilderError> {
    if ledger.uploads.len() != entries.len()
        || ledger.manifests.len() != entries.len() + ledger.retired_paths.len()
    {
        return Err(invalid("生产索引与上传时间账本范围不符"));
    }
    let mut archives = HashMap::new();
    for (hash, entry) in entries {
        let proof = entry
            .manifest
            .as_ref()
            .ok_or_else(|| invalid("缺少受控路径清单"))?;
        let meta = &entry.narinfo_meta;
        let identity = (meta.file_size, entry.nar_size, nix32(&meta.nar_hash));
        if archives
            .insert(&entry.nar_digest, identity.clone())
            .is_some_and(|prior| prior != identity)
        {
            return Err(invalid("共享归档的原始内容或压缩大小冲突"));
        }
        if !ledger.uploads.contains_key(hash)
            || ledger.retired_paths.contains_key(&proof.digest)
            || ledger.manifests.get(&proof.digest).is_none_or(|artifact| {
                artifact.nar_digest != entry.nar_digest
                    || Some(artifact.compressed_size) != meta.file_size
            })
        {
            return Err(invalid("生产条目缺少对应的上传时间或受控归档"));
        }
    }
    if official_closure(entries, &ledger.official)?.len() != ledger.official.len() {
        return Err(invalid("生产快照含有不可达的官方证明"));
    }
    Ok(())
}

// 覆盖每条私有边和可达的官方边。完整路径必须逐边检查，只有遍历子图时才按哈希去重。
fn official_closure(
    entries: &Entries,
    proofs: &Proofs,
) -> Result<HashSet<StoreHash>, BuilderError> {
    let mut visited = HashSet::new();
    let mut pending = entries
        .values()
        .map(|entry| &entry.narinfo_meta.references)
        .collect::<Vec<_>>();
    while let Some(references) = pending.pop() {
        for reference in references {
            let path = format!("/nix/store/{reference}");
            let hash = validate_store_path(&path)?;
            if let Some(dep) = entries.get(&hash) {
                if dep.narinfo_meta.store_path != path {
                    return Err(invalid("私有依赖完整路径不符"));
                }
                continue;
            }
            let proof = proofs
                .get(&hash)
                .ok_or_else(|| invalid("生产索引缺少完整的依赖路径"))?;
            if proof.store_path != path {
                return Err(invalid("官方依赖完整路径不符"));
            }
            if visited.insert(hash.clone()) {
                if proof.verify().is_none_or(|(key, _)| key != hash) {
                    return Err(invalid("官方依赖签名不符"));
                }
                pending.push(&proof.references);
            }
        }
    }
    Ok(visited)
}

#[cfg(feature = "test-ghcr")]
use {crate::options::SigningKeyArgs, nixcache_core::SystemArch, nixcache_ghcr::ReqwestTransport};

#[cfg(feature = "test-ghcr")]
pub async fn fixture(
    oci: &OciClient<ReqwestTransport>,
    signing: &SigningKeyArgs,
    paths: Vec<String>,
    prepare_only: bool,
) -> Result<(), BuilderError> {
    use crate::{
        env::Env,
        nix::{NixCli, ParallelExportConfig, ParallelExporter, official},
        receipt::{content, trust},
    };

    let signing_key_file = signing.resolve_signing_key_str();
    let key = trust(signing_key_file.as_deref()).await?;
    check_private_package(oci).await?;
    let snapshot = Production::load(oci, &key, None).await?;
    let mut observed = HashSet::new();
    let mut added = Vec::new();
    let mut official = Vec::new();
    for item in NixCli.local_path_infos(&paths).await? {
        let hash = validate_store_path(&item.path)?;
        if let Some(entry) = snapshot.entries.get(&hash) {
            if entry.fingerprint() != Some(content(&item)?) {
                return Err(invalid("复用内容不符"));
            }
        } else if let Some(proof) = official::local(&item, &content(&item)?) {
            official.push(proof);
            continue;
        } else {
            added.push(item.path);
        }
        observed.insert(hash);
    }
    let config = ParallelExportConfig {
        system: Env::get("NIXCACHE_SYSTEM")
            .as_deref()
            .map(SystemArch::parse_strict)
            .transpose()?
            .unwrap_or_else(SystemArch::detect_current),
        signing_key_file,
        strict: true,
        ..Default::default()
    };
    let report = ParallelExporter::export_and_upload_paths(&added, oci, &config).await?;
    let plan = snapshot
        .prepare(oci, report.successful, &observed, official)
        .await?;
    if !prepare_only {
        plan.commit(oci).await?;
    }
    Ok(())
}
