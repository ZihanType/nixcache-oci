//! 从包内留存的不可变版本重建。旧生产清单只用于检测并发变化，不读取其中任何层。
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
};

use error2::prelude::*;
use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{
    CacheIndexRoot, IndexEntry, NarDigest, PublicKey, StoreHash, Timestamp, UploadLedger,
    UploadLedgerDraft, cli_result, diagnostic,
    error::core_error,
    json::json_error,
    retention::{Isolation, ManagedArchive},
};
use nixcache_ghcr::{
    ContentDigest, INDEX_TAG as TAG, OciClient, OciTag, PreparedIndex, ReqwestTransport, VersionId,
    client::{PATH_PREFIX, PathCandidate, SCHEDULING},
    manifest::INITIAL_MARKER,
    roles::Rebuild,
};
use serde::Serialize;
use serde_json::to_string;
use time::UtcDateTime;

use crate::{
    BuilderError,
    error::builder_error,
    init::check_private_package,
    inputs::Inputs,
    nix::official,
    production::{
        Entries, Production, check_ledger_and_references, isolated, publication_time, write_shards,
    },
    registry::Access,
    round::VERIFY_CONCURRENCY,
    snapshot::archives::verify_uploaded,
    validation::rebuild_error,
};

type Registry = OciClient<ReqwestTransport>;

#[must_use]
pub(crate) struct RebuiltIndex<'a> {
    index: &'a PreparedIndex,
    existing: bool,
}

impl<'a> RebuiltIndex<'a> {
    pub(crate) fn parts(self) -> (&'a PreparedIndex, bool) {
        (self.index, self.existing)
    }
}

#[must_use]
pub(crate) struct ProbePassed<'a>(&'a Access<Rebuild>);

impl<'a> ProbePassed<'a> {
    pub(crate) fn writer(self) -> &'a Access<Rebuild> {
        self.0
    }
}

pub(crate) async fn run(oci: Access<Rebuild>, ctx: &Inputs) -> Result<(), BuilderError> {
    // 注册表错误可能包含私有路径、URL 和清单摘要，CI 只显示阶段和计数。
    rebuild(&oci, ctx).await.map_err(|error| {
        error
            .context(rebuild_error::Failed2)
            .context(builder_error::Rebuild2)
    })
}

type Versions = BTreeMap<NarDigest, (VersionId, BTreeSet<OciTag>)>;

async fn inventory(oci: &Registry) -> Result<Versions, BuilderError> {
    let mut versions = Versions::new();
    for row in oci
        .github()
        .context(builder_error::Oci2)?
        .verified_versions()
        .await
        .context(builder_error::Oci2)?
    {
        versions.insert(
            row.digest().clone(),
            (row.id(), row.tags().iter().cloned().collect()),
        );
    }
    // Packages 列表与 Registry 标签各自可见时间不同。不能在尚未收敛时覆盖旧入口。
    for name in [TAG, INITIAL_MARKER, SCHEDULING] {
        let listed = versions
            .iter()
            .find(|(_, (_, tags))| tags.contains(&name))
            .map(|(digest, _)| ContentDigest::from(digest));
        let actual = oci
            .manifests()
            .get_with_digest(&name)
            .await
            .context(builder_error::Oci2)?;
        if listed != actual.map(|raw| raw.into_digest()) || (name != TAG && listed.is_none()) {
            return Err(rebuild_error::TagMismatch2
                .build()
                .context(builder_error::Rebuild2));
        }
    }
    Ok(versions)
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    versions: usize,
    archives: usize,
    invalid_archives: usize,
    invalid_manifests: usize,
    conflicts: usize,
    paths: usize,
    official: usize,
    unresolved: usize,
    isolated: usize,
    probe_verified: bool,
}

async fn select(
    oci: &Registry,
    key: &PublicKey,
    versions: &Versions,
    report: &mut Report,
) -> Result<(Entries, UploadLedgerDraft), BuilderError> {
    let mut items = stream::iter(versions)
        .map(|(digest, (_, labels))| async move {
            let raw = oci
                .manifests()
                .get_with_digest(&ContentDigest::from(digest))
                .await
                .context(builder_error::Oci2)?
                .ok_or(
                    rebuild_error::Unreadable2
                        .build()
                        .context(builder_error::Rebuild2),
                )?;
            Ok::<_, BuilderError>(oci.paths().candidate(&raw, labels, key))
        })
        .buffer_unordered(VERIFY_CONCURRENCY);
    let mut grouped = BTreeMap::<StoreHash, Vec<IndexEntry>>::new();
    let mut digests = HashSet::new();
    let mut rejected = BTreeSet::new();
    while let Some(item) = items.try_next().await.attach()? {
        match item {
            PathCandidate::Verified(path) => {
                let (hash, entry) = path.into_parts();
                digests.insert(entry.nar_digest.clone());
                grouped.entry(hash).or_default().push(entry);
            }
            PathCandidate::Damaged(hashes) => {
                report.invalid_manifests = report
                    .invalid_manifests
                    .checked_add(1)
                    .context(rebuild_error::CountOverflow2)
                    .context(builder_error::Rebuild2)?;
                rejected.extend(hashes);
            }
            PathCandidate::Other => {}
        }
    }
    let sizes = stream::iter(digests)
        .map(|digest| async move {
            let size = oci
                .blobs()
                .head_size(&ContentDigest::from(&digest))
                .await
                .context(builder_error::Oci2)?;
            Ok::<_, BuilderError>((digest, size))
        })
        .buffer_unordered(VERIFY_CONCURRENCY)
        .try_collect::<BTreeMap<_, _>>()
        .await
        .attach()?;
    report.archives = sizes.len();
    let mut entries = Entries::new();
    let mut ledger = UploadLedger::for_repository(
        oci.repo().clone(),
        oci.authority().into(),
        publication_time(),
    )
    .context(builder_error::Core2)?
    .into_draft();
    let damaged = |entry: &IndexEntry| {
        sizes[&entry.nar_digest] != entry.narinfo_meta.file_size.map(|size| size.get())
    };
    // 先排除与可用副本声明相矛盾的坏版本。没有可用副本且声明一致时，
    // 仍保留可信清单以待归档修复。同一摘要不能为两份不同原始 NAR 作证。
    let usable = grouped
        .values()
        .flatten()
        .filter(|entry| !damaged(entry))
        .map(|e| e.nar_digest.clone())
        .collect::<HashSet<_>>();
    let superseded = |entry: &IndexEntry| damaged(entry) && usable.contains(&entry.nar_digest);
    let mut identities = BTreeMap::new();
    let mut ambiguous = BTreeSet::new();
    for entry in grouped.values().flatten().filter(|e| !superseded(e)) {
        let raw = (
            entry.narinfo_meta.file_size,
            entry.nar_size,
            entry.narinfo_meta.nar_hash.nix32(),
        );
        if identities
            .insert(entry.nar_digest.clone(), raw)
            .is_some_and(|prior| prior != raw)
        {
            ambiguous.insert(entry.nar_digest.clone());
        }
    }
    report.conflicts = report
        .conflicts
        .checked_add(ambiguous.len())
        .context(rebuild_error::CountOverflow2)
        .context(builder_error::Rebuild2)?;
    for (hash, mut candidates) in grouped {
        report.invalid_archives = report
            .invalid_archives
            .checked_add(candidates.iter().filter(|item| damaged(item)).count())
            .context(rebuild_error::CountOverflow2)
            .context(builder_error::Rebuild2)?;
        candidates.retain(|entry| !superseded(entry) && !ambiguous.contains(&entry.nar_digest));
        if candidates.is_empty() {
            rejected.insert(hash);
            continue;
        }
        // candidate 已核实所有路径标签。压缩版相同时优先选规范标签指向的原件，
        // 避免仅有附加签名差异的无标签清单在下次验收时被判为缺失。
        let untagged = |entry: &IndexEntry| {
            entry.manifest.as_ref().is_none_or(|m| {
                !versions[&m.digest]
                    .1
                    .iter()
                    .any(|t| t.as_str().starts_with(PATH_PREFIX))
            })
        };
        candidates.sort_unstable_by(|a, b| {
            let rank = |entry: &IndexEntry| (damaged(entry), entry.narinfo_meta.file_size);
            rank(a)
                .cmp(&rank(b))
                .then(a.nar_digest.cmp(&b.nar_digest))
                .then_with(|| untagged(a).cmp(&untagged(b)))
                .then_with(|| {
                    a.manifest
                        .as_ref()
                        .map(|m| &m.digest)
                        .cmp(&b.manifest.as_ref().map(|m| &m.digest))
                })
        });
        let entry = &candidates[0];
        if damaged(entry) {
            ledger.isolated.insert(hash.clone(), Isolation::Archive);
        } else if candidates
            .iter()
            .skip(1)
            .any(|other| !damaged(other) && other.fingerprint() != entry.fingerprint())
        {
            ledger.isolated.insert(hash.clone(), Isolation::Conflict);
            report.conflicts = report
                .conflicts
                .checked_add(1)
                .context(rebuild_error::CountOverflow2)
                .context(builder_error::Rebuild2)?;
        }
        entries.insert(hash, Arc::new(candidates.swap_remove(0)));
    }
    rejected.retain(|hash| !entries.contains_key(hash));
    ledger.unverified = rejected;
    Ok((entries, ledger))
}

/// 以哈希合并网络请求，逐条完整路径校验引用。失败的单条边只隔离其引用方。
async fn dependencies(
    entries: &Entries,
    ledger: &mut UploadLedgerDraft,
) -> Result<(), BuilderError> {
    let client = official::client().attach()?;
    let mut fetched = BTreeMap::new();
    let mut pending = entries
        .values()
        .flat_map(|e| e.narinfo_meta.references.clone())
        .collect::<Vec<_>>();
    while !pending.is_empty() {
        let mut unknown = BTreeSet::new();
        let mut edges = Vec::new();
        for reference in pending.drain(..) {
            let path = reference.to_path();
            let hash = path.hash().clone();
            if let Some(entry) = entries.get(&hash) {
                if entry.narinfo_meta.store_path != path {
                    ledger.unresolved.insert(path);
                }
            } else if ledger.unverified.contains(&hash) {
                ledger.unresolved.insert(path);
            } else {
                if !fetched.contains_key(&hash) {
                    unknown.insert(hash.clone());
                }
                edges.push((hash, path));
            }
        }
        let mut responses = stream::iter(unknown)
            .map(|hash| {
                let client = &client;
                async move {
                    let proof = official::recover(client, &hash).await.attach()?;
                    Ok::<_, BuilderError>((hash, proof))
                }
            })
            .buffer_unordered(VERIFY_CONCURRENCY);
        while let Some((hash, proof)) = responses.try_next().await.attach()? {
            fetched.insert(hash, proof);
        }
        for (hash, path) in edges {
            if let Some(proof) = fetched[&hash].as_ref().filter(|p| p.store_path == path) {
                ledger.official.entry(hash).or_insert_with(|| {
                    pending.extend(proof.references.iter().cloned());
                    proof.clone()
                });
            } else {
                ledger.unresolved.insert(path);
            }
        }
    }
    Ok(())
}

/// 首次导入和无索引重建共享同一保留起点，隔离范围只决定可读性。
fn renew(
    entries: &Entries,
    ledger: &mut UploadLedgerDraft,
    hidden: &HashSet<StoreHash>,
    now: UtcDateTime,
) -> Result<(), BuilderError> {
    let batch = Timestamp::precise(now)
        .context(core_error::Type2)
        .context(builder_error::Core2)?;
    ledger.updated = batch.clone();
    ledger.rebuilt_at = Some(batch.clone());
    for (hash, entry) in entries {
        ledger.uploads.insert(hash.clone(), batch.clone());
        ledger.manifests.insert(
            entry
                .manifest
                .as_ref()
                .ok_or(
                    rebuild_error::MissingManifest2
                        .build()
                        .context(builder_error::Rebuild2),
                )?
                .digest
                .clone(),
            ManagedArchive::try_new(
                entry.nar_digest.clone(),
                entry
                    .narinfo_meta
                    .file_size
                    .ok_or(
                        rebuild_error::MissingSize2
                            .build()
                            .context(builder_error::Rebuild2),
                    )?
                    .get(),
            )
            .context(builder_error::Core2)?,
        );
    }
    ledger.track_publication(batch);
    check_ledger_and_references(ledger, entries).attach()?;
    if !entries
        .iter()
        .any(|(hash, e)| !hidden.contains(hash) && is_probe(e))
    {
        return Err(rebuild_error::MissingProbe2
            .build()
            .context(builder_error::Rebuild2));
    }
    Ok(())
}

async fn verify_probe(oci: &Registry, recovered: &Production) -> Result<(), BuilderError> {
    let probe = recovered
        .entries
        .iter()
        .filter(|(hash, e)| !recovered.is_isolated(hash) && is_probe(e))
        .map(|(_, e)| e)
        .min_by_key(|e| &e.narinfo_meta.store_path)
        .ok_or(
            rebuild_error::ReadProbe2
                .build()
                .context(builder_error::Rebuild2),
        )?;
    verify_uploaded(oci, probe).await.attach()?;
    Ok(())
}

async fn verify_current<'a>(
    oci: &'a Access<Rebuild>,
    recovered: &Production,
) -> Result<ProbePassed<'a>, BuilderError> {
    verify_probe(oci, recovered).await.attach()?;
    if oci
        .manifests()
        .get_with_digest(&TAG)
        .await
        .context(builder_error::Oci2)?
        .is_none_or(|raw| raw.digest() != recovered.digest())
    {
        return Err(rebuild_error::ProbeChanged2
            .build()
            .context(builder_error::Rebuild2));
    }
    Ok(ProbePassed(oci))
}

async fn rebuild(oci: &Access<Rebuild>, ctx: &Inputs) -> Result<(), BuilderError> {
    check_private_package(oci).await.attach()?;
    oci.pause().await.context(builder_error::Oci2)?;
    // 开始恢复后，即使缺少独立信任根也必须保持暂停。
    let key = ctx.public_key().context(builder_error::Cli2)?.to_owned();
    let versions = inventory(oci).await.attach()?;
    let mut report = Report {
        versions: versions.len(),
        ..Report::default()
    };
    let (entries, mut ledger) = select(oci, &key, &versions, &mut report).await.attach()?;
    dependencies(&entries, &mut ledger).await.attach()?;
    let hidden = isolated(&entries, &ledger).attach()?;
    let now = publication_time();
    renew(&entries, &mut ledger, &hidden, now).attach()?;
    let mut root = CacheIndexRoot::for_repository(oci.repo().clone(), oci.authority())
        .context(builder_error::Core2)?;
    let dirty = entries
        .keys()
        .map(StoreHash::shard_id)
        .collect::<HashSet<_>>();
    write_shards(oci, &mut root, entries, dirty, key.clone(), now)
        .await
        .attach()?;
    let layer = oci
        .ledger(&ledger.finish().context(builder_error::Core2)?)
        .await
        .context(builder_error::Oci2)?;
    let body = oci
        .root(&root, &layer, now)
        .await
        .context(builder_error::Oci2)?;
    check_private_package(oci).await.attach()?;
    if versions != inventory(oci).await.attach()? {
        return Err(rebuild_error::InventoryChanged2
            .build()
            .context(builder_error::Rebuild2));
    }
    // 响应丢失时只通过原始清单摘要判定提交结果，不能重放 PUT。
    let submitted = oci
        .rebuild(RebuiltIndex {
            index: &body,
            existing: versions.values().any(|(_, tags)| tags.contains(&TAG)),
        })
        .await
        .attach();
    if matches!(submitted, Ok(false)) {
        return Err(rebuild_error::Concurrent2
            .build()
            .context(builder_error::Rebuild2));
    }
    if let Err(error) = &submitted {
        diagnostic!(
            "重建提交未获确认，按摘要只读回查\n{}",
            error.backtrace().error_message()
        );
    }
    let recovered = Production::load(oci, &key, None)
        .await
        .attach()
        .and_then(|current| {
            if current.digest() == body.digest() {
                Ok(current)
            } else {
                Err(rebuild_error::PublishedChanged2
                    .build()
                    .context(builder_error::Rebuild2))
            }
        })
        .map_err(|read| match submitted {
            Err(commit) => Box::new(read)
                .context(rebuild_error::CommitAndRead2 {
                    commit: Box::new(commit),
                })
                .context(builder_error::Rebuild2),
            Ok(_) => read,
        })?;
    let verified = verify_current(oci, &recovered).await.attach()?;
    verified.resume().await.context(builder_error::Oci2)?;

    report.official = recovered.ledger.official.len();
    report.unresolved = recovered.ledger.unresolved.len();
    report.paths = recovered.entries.len();
    report.isolated = hidden.len();
    report.probe_verified = true;
    cli_result!(
        "{}",
        to_string(&report)
            .context(json_error::Encode2)
            .context(builder_error::Json2)?
    );
    Ok(())
}

fn is_probe(entry: &IndexEntry) -> bool {
    // 独立探针只有平台和轮次两段文本。两个 4 KiB 页足以容纳 NAR 包装与压缩开销。
    const LIMIT: u64 = 8192;
    entry.name == "nixcache-probe"
        && entry.narinfo_meta.references.is_empty()
        && entry.nar_size.get() <= LIMIT
        && entry
            .narinfo_meta
            .file_size
            .is_some_and(|size| size.get() <= LIMIT)
}
