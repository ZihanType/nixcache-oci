//! 维护操作仅暴露对本用途有意义的修改。只读视图不能取出可变的上传时间表。
use std::{
    collections::{HashMap, HashSet},
    marker::PhantomData,
    ops::Deref,
    sync::Arc,
};

use error2::prelude::*;
use nixcache_core::{
    NarDigest, ShardId, SnapshotId, StoreHash, StorePath, Timestamp, UploadLedgerDraft,
    error::core_error,
    retention::{Isolation, ManagedArchive, Retry},
};
use nixcache_ghcr::{
    ContentDigest, GitHubPackageVersion,
    roles::{Gc, Repair, Replace},
};
use time::UtcDateTime;

use super::{Production, ProductionDraft, Staged, publication_time};
use crate::{
    BuilderError,
    error::builder_error,
    gc_report::ExpiredPath,
    registry::Access,
    retention::{ConfirmedAbsent, Versions, retention_error},
};

#[must_use]
pub(crate) struct Changes<R> {
    draft: ProductionDraft,
    dirty: HashSet<ShardId>,
    role: PhantomData<R>,
}

impl<R> Deref for Changes<R> {
    type Target = ProductionDraft;

    fn deref(&self) -> &Self::Target {
        &self.draft
    }
}

impl Production {
    fn changes<R>(self) -> Changes<R> {
        Changes {
            draft: self.0,
            dirty: HashSet::new(),
            role: PhantomData,
        }
    }

    pub(crate) fn into_gc(self) -> Changes<Gc> {
        self.changes()
    }

    pub(crate) fn into_repair(self) -> Changes<Repair> {
        self.changes()
    }
}

#[must_use]
pub(crate) struct Pending<'a, R: Replace> {
    staged: Staged,
    writer: &'a Access<R>,
}
impl<R: Replace> Pending<'_, R> {
    pub(crate) fn digest(&self) -> &ContentDigest {
        self.staged.digest()
    }

    pub(crate) async fn commit(self) -> Result<(), BuilderError> {
        self.staged.commit(self.writer).await.attach()
    }
}

impl Changes<Gc> {
    pub(crate) fn expire(
        &mut self,
        versions: &Versions,
        days: u64,
        now: UtcDateTime,
    ) -> Result<(bool, Vec<ExpiredPath>), BuilderError> {
        let production = &mut self.draft;
        let ledger = &mut production.ledger;
        let corrected = confirm_publications(ledger, versions).attach()?;
        let entries = Arc::make_mut(&mut production.entries);
        let expired = ledger
            .checked()
            .context(builder_error::Core2)?
            .expired_hashes(
                entries.iter().map(|(hash, entry)| (hash, entry.as_ref())),
                days,
                now,
            )
            .context(builder_error::Core2)?;

        let mut removed = Vec::new();
        for hash in &expired {
            let entry = entries
                .remove(hash)
                .ok_or_else(|| retention_error::MissingExpired2 { hash: hash.clone() }.build())
                .context(builder_error::Retention2)?;
            let proof = entry
                .manifest
                .as_ref()
                .ok_or_else(|| retention_error::MissingManifest2 { hash: hash.clone() }.build())
                .context(builder_error::Retention2)?;
            ledger.uploads.remove(hash);
            ledger.isolated.remove(hash);
            ledger.repaired.remove(hash);
            ledger
                .retired_paths
                .insert(proof.digest.clone(), entry.narinfo_meta.store_path.clone());
            self.dirty.insert(hash.shard_id());
            removed.push(entry);
        }
        let live = entries
            .values()
            .map(|entry| &entry.nar_digest)
            .collect::<HashSet<_>>();
        let expired_paths = removed
            .iter()
            .map(|entry| ExpiredPath {
                store_path: entry.narinfo_meta.store_path.to_string(),
                nar_digest: entry.nar_digest.clone(),
                stored_bytes: entry.narinfo_meta.file_size.map(|n| n.get()),
                shared: live.contains(&entry.nar_digest),
            })
            .collect::<Vec<_>>();

        Ok((corrected, expired_paths))
    }

    pub(crate) fn orphan(&mut self, digest: NarDigest, path: StorePath, archive: ManagedArchive) {
        self.draft.ledger.retired_paths.insert(digest.clone(), path);
        self.draft.ledger.manifests.insert(digest, archive);
    }

    pub(crate) fn checkpoint(&mut self, confirmed: ConfirmedAbsent<'_>) {
        let ledger = &mut self.draft.ledger;
        for digest in confirmed.digests() {
            if ledger.retired_paths.remove(digest).is_some() {
                ledger.manifests.remove(digest);
            }
            ledger.history.remove(digest);
        }
    }

    pub(crate) async fn stage_gc(
        self,
        writer: &Access<Gc>,
        now: UtcDateTime,
    ) -> Result<Pending<'_, Gc>, BuilderError> {
        let staged = self.draft.stage(writer, self.dirty, now).await.attach()?;
        Ok(Pending { staged, writer })
    }
}

impl Changes<Repair> {
    pub(crate) fn isolate(&mut self, hash: &StoreHash, cause: Isolation) {
        isolate(&mut self.draft.ledger, hash, cause);
    }

    pub(crate) fn release(&mut self, hash: StoreHash) {
        self.draft.ledger.isolated.remove(&hash);
        self.draft.ledger.repaired.insert(hash);
    }

    pub(crate) fn register(&mut self, token: SnapshotId, ticket: Retry) {
        self.draft.ledger.retries.entry(token).or_insert(ticket);
    }

    pub(crate) fn claim(&mut self, token: SnapshotId, ticket: Retry) {
        self.draft.ledger.retries.insert(token, ticket.claim());
    }

    pub(crate) async fn stage_repair(
        self,
        writer: &Access<Repair>,
    ) -> Result<Pending<'_, Repair>, BuilderError> {
        self.draft.verify_releases(writer).await.attach()?;
        let staged = self
            .draft
            .stage(writer, HashSet::new(), publication_time())
            .await
            .attach()?;
        Ok(Pending { staged, writer })
    }
}

pub(crate) fn isolate(ledger: &mut UploadLedgerDraft, hash: &StoreHash, cause: Isolation) {
    // 上一次修复可能尚未参与发布。再次隔离后要等下一次修复，不能沿用旧的待验标记。
    ledger.repaired.remove(hash);
    // 正文故障覆盖清单故障。已有的内容冲突或依赖缺失仍须分别处理。
    let active = ledger.isolated.entry(hash.clone()).or_insert(cause);
    if *active == Isolation::Manifest && cause == Isolation::Archive {
        *active = cause;
    }
}

fn confirm_publications(
    ledger: &mut UploadLedgerDraft,
    versions: &Versions,
) -> Result<bool, BuilderError> {
    if ledger.pending_commits.is_empty() {
        return Ok(false);
    }
    let mut confirmed = HashMap::new();
    for (at, source) in &ledger.pending_commits {
        let created = source
            .as_ref()
            .and_then(|digest| versions.get(digest))
            .and_then(GitHubPackageVersion::created_at)
            .ok_or_else(|| {
                retention_error::UnknownPublication2 {
                    value: at.to_string(),
                }
                .build()
            })
            .context(builder_error::Retention2)?;
        // 服务端时间可能只有秒精度，不允许把原有的亚秒级起点向前移。
        let start = Timestamp::precise(created.max(at.utc()))
            .context(core_error::Type2)
            .context(builder_error::Core2)?;
        if start.utc() > ledger.updated.utc() {
            ledger.updated = start.clone();
        }
        confirmed.insert(at, start);
    }
    for at in ledger.uploads.values_mut().chain(&mut ledger.rebuilt_at) {
        if let Some(start) = confirmed.get(at) {
            at.clone_from(start);
        }
    }
    ledger.pending_commits.clear();
    Ok(true)
}
