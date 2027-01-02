// 上传时间与内容分片分开记录；仅成功发布刷新，GC 不依赖永久保留根。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    num::{NonZeroU32, NonZeroU64},
    ops::Deref,
};

use error2::prelude::*;
use serde::{Deserialize, Serialize};
use time::{SignedDuration, UtcDateTime};

use crate::{
    BuildRound, CoreError, IndexEntry, LedgerError, NarDigest, NixHash, NixSignature, RegistryHost,
    Repository, RunAttempt, RunId, SnapshotId, SnapshotRetry, StoreHash, StorePath, Timestamp,
    error::{checked, core_error, ledger_error},
    maps::{unique_set, unique_tree},
    metadata::OfficialEvidence,
    signature::fingerprint,
    types::{Version, omitted_only},
};

pub const UPLOAD_LEDGER_VERSION: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "ArchiveFields")]
#[must_use]
pub struct ManagedArchive(ArchiveFields);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ArchiveFields {
    pub nar_digest: NarDigest,
    pub compressed_size: NonZeroU64,
}

impl Deref for ManagedArchive {
    type Target = ArchiveFields;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<ArchiveFields> for ManagedArchive {
    type Error = CoreError;

    fn try_from(fields: ArchiveFields) -> Result<Self, Self::Error> {
        Ok(Self(fields))
    }
}

impl ManagedArchive {
    pub fn try_new(nar_digest: NarDigest, compressed_size: u64) -> Result<Self, CoreError> {
        let Some(compressed_size) = NonZeroU64::new(compressed_size) else {
            return Err(invalid(
                ledger_error::ZeroSize2 { digest: nar_digest }.build(),
            ));
        };
        Ok(Self(ArchiveFields {
            nar_digest,
            compressed_size,
        }))
    }
}

/// 已有可信 Nix 签名但缺少正文，保留逐字节验签所需的原文与从中解析出的完整路径。
#[must_use]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "FingerprintWire")]
pub struct SignedFingerprint {
    #[serde(skip)]
    path: StorePath,
    fingerprint: String,
    signature: NixSignature,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FingerprintWire {
    fingerprint: String,
    signature: NixSignature,
}

impl TryFrom<FingerprintWire> for SignedFingerprint {
    type Error = CoreError;

    fn try_from(input: FingerprintWire) -> Result<Self, CoreError> {
        let bad = || invalid(ledger_error::Fingerprint2.build());
        let mut parts = input.fingerprint.split(';');
        let path = StorePath::parse(parts.nth(1).ok_or_else(bad)?).context(core_error::Type2)?;
        let hash = NixHash::parse(parts.next().ok_or_else(bad)?).context(core_error::Type2)?;
        let size = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
        let refs = parts
            .next()
            .ok_or_else(bad)?
            .split_terminator(',')
            .map(StorePath::parse)
            .collect::<Result<Vec<_>, _>>()
            .context(core_error::Type2)?;
        if fingerprint(&path, &hash, size, &refs) != input.fingerprint {
            return Err(bad());
        }
        Ok(Self {
            path,
            fingerprint: input.fingerprint,
            signature: input.signature,
        })
    }
}
impl SignedFingerprint {
    pub fn try_new(fingerprint: String, signature: String) -> Result<Self, CoreError> {
        FingerprintWire {
            fingerprint,
            signature: signature.parse().context(core_error::Type2)?,
        }
        .try_into()
        .attach()
    }

    pub fn path(&self) -> &StorePath {
        &self.path
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn signature(&self) -> &NixSignature {
        &self.signature
    }
}

/// 保存直接故障。依赖方的隔离由当前引用图推导，避免部分修复提前放行。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Isolation {
    Manifest,
    Archive,
    Conflict,
    Dependency,
}

/// 按秒记录快照冻结时间，仅接受可还原的 UTC 时间。
#[must_use]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "i64", into = "i64")]
pub struct FrozenAt(UtcDateTime);

impl TryFrom<i64> for FrozenAt {
    type Error = CoreError;

    fn try_from(value: i64) -> Result<Self, CoreError> {
        UtcDateTime::from_unix_timestamp(value)
            .map(Self)
            .map_err(|_| invalid(ledger_error::InvalidRetry2 { value }.build()))
    }
}
impl From<FrozenAt> for i64 {
    fn from(at: FrozenAt) -> Self {
        at.get()
    }
}
impl FrozenAt {
    pub fn get(self) -> i64 {
        self.0.unix_timestamp()
    }

    pub fn utc(self) -> UtcDateTime {
        self.0
    }
}

/// 由首次签发时刻和调用方指定的小时数确定的排他上界。
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "i64", into = "i64")]
pub struct ExpiresAt(UtcDateTime);

impl ExpiresAt {
    pub fn after(start: UtcDateTime, hours: NonZeroU32) -> Result<Self, CoreError> {
        start
            .checked_add(SignedDuration::hours(i64::from(hours.get())))
            .map(Self)
            .ok_or_else(|| invalid(ledger_error::InvalidExpiry2.build()))
    }

    pub fn utc(self) -> UtcDateTime {
        self.0
    }
}
impl TryFrom<i64> for ExpiresAt {
    type Error = CoreError;

    fn try_from(value: i64) -> Result<Self, CoreError> {
        UtcDateTime::from_unix_timestamp(value)
            .map(Self)
            .map_err(|_| invalid(ledger_error::InvalidExpiry2.build()))
    }
}
impl From<ExpiresAt> for i64 {
    fn from(end: ExpiresAt) -> Self {
        end.utc().unix_timestamp()
    }
}

#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RetryOrigin {
    run: RunId,
    round: BuildRound,
    attempt: RunAttempt,
    frozen_at: FrozenAt,
    expires_at: ExpiresAt,
}
impl RetryOrigin {
    pub(crate) fn try_new(
        run: RunId,
        round: BuildRound,
        attempt: RunAttempt,
        frozen_at: FrozenAt,
        expires_at: ExpiresAt,
    ) -> Result<Self, CoreError> {
        if expires_at.utc() <= frozen_at.utc() {
            return Err(invalid(ledger_error::InvalidExpiry2.build()));
        }
        if round.get() > attempt.get() {
            return Err(invalid(
                ledger_error::RetryOrder2 { round, attempt }.build(),
            ));
        }
        Ok(Self {
            run,
            round,
            attempt,
            frozen_at,
            expires_at,
        })
    }

    pub(crate) fn run(self) -> RunId {
        self.run
    }

    pub(crate) fn round(self) -> BuildRound {
        self.round
    }

    pub(crate) fn attempt(self) -> RunAttempt {
        self.attempt
    }

    pub(crate) fn expires_at(self) -> ExpiresAt {
        self.expires_at
    }

    pub(crate) fn frozen_at(self) -> FrozenAt {
        self.frozen_at
    }
}

/// 同一冻结快照只能领取一次自动复验，领取和隔离都不刷新保留期。
#[must_use]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RetryWire", into = "RetryWire")]
pub struct Retry {
    origin: RetryOrigin,
    claimed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryWire {
    run: RunId,
    round: BuildRound,
    attempt: RunAttempt,
    frozen_at: FrozenAt,
    expires_at: ExpiresAt,
    claimed: bool,
}

impl TryFrom<RetryWire> for Retry {
    type Error = CoreError;

    fn try_from(wire: RetryWire) -> Result<Self, CoreError> {
        Ok(Self {
            origin: RetryOrigin::try_new(
                wire.run,
                wire.round,
                wire.attempt,
                wire.frozen_at,
                wire.expires_at,
            )
            .attach()?,
            claimed: wire.claimed,
        })
    }
}

impl From<Retry> for RetryWire {
    fn from(ticket: Retry) -> Self {
        let RetryOrigin {
            run,
            round,
            attempt,
            frozen_at,
            expires_at,
        } = ticket.origin;
        Self {
            run,
            round,
            attempt,
            frozen_at,
            expires_at,
            claimed: ticket.claimed,
        }
    }
}

impl Retry {
    pub fn try_new(
        run: RunId,
        round: BuildRound,
        attempt: RunAttempt,
        frozen_at: FrozenAt,
        expires_at: ExpiresAt,
    ) -> Result<Self, CoreError> {
        Ok(Self {
            origin: RetryOrigin::try_new(run, round, attempt, frozen_at, expires_at).attach()?,
            claimed: false,
        })
    }

    pub fn claimed(&self) -> bool {
        self.claimed
    }

    pub fn claim(mut self) -> Self {
        self.claimed = true;
        self
    }

    pub fn snapshot(&self) -> SnapshotRetry {
        SnapshotRetry(self.origin)
    }

    pub fn active(&self, now: UtcDateTime) -> bool {
        self.snapshot().active(now)
    }
}
#[must_use]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "UploadLedgerDraft")]
pub struct UploadLedger(UploadLedgerDraft);

impl Deref for UploadLedger {
    type Target = UploadLedgerDraft;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<UploadLedgerDraft> for UploadLedger {
    type Error = CoreError;

    fn try_from(draft: UploadLedgerDraft) -> Result<Self, Self::Error> {
        draft.validate().attach()?;
        Ok(Self(draft))
    }
}

impl UploadLedger {
    pub fn new(repo: String, registry: String, now: UtcDateTime) -> Result<Self, CoreError> {
        Self::for_repository(
            repo.parse().context(core_error::Type2)?,
            RegistryHost::try_from(registry).context(core_error::Type2)?,
            now,
        )
        .attach()
    }

    pub fn for_repository(
        repo: Repository,
        registry: RegistryHost,
        now: UtcDateTime,
    ) -> Result<Self, CoreError> {
        UploadLedgerDraft::empty(repo, registry, now)
            .attach()?
            .finish()
            .attach()
    }

    pub fn into_draft(self) -> UploadLedgerDraft {
        self.0
    }

    pub fn set_updated(&mut self, time: UtcDateTime) -> Result<(), CoreError> {
        let updated = Timestamp::precise(time).context(core_error::Type2)?;
        if updated.utc() < self.updated.utc() {
            return Err(invalid(
                ledger_error::TimeOrder2 {
                    time: self.updated.clone(),
                }
                .build(),
            ));
        }
        let mut draft = self.0.clone();
        draft.updated = updated;
        *self = draft.finish().attach()?;
        Ok(())
    }
}

/// 发布、重建和回收过程中允许暂时不完整的改动。只有完成校验的账本可以写入 GHCR。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[must_use]
pub struct UploadLedgerDraft {
    version: Version<UPLOAD_LEDGER_VERSION>,
    pub repo: Repository,
    pub registry: RegistryHost,
    pub updated: Timestamp,
    // 重建时剩余压缩版本和冲突副本也享有完整保留期，不以原始创建时间提前回收。
    #[serde(
        default,
        deserialize_with = "omitted_only",
        skip_serializing_if = "Option::is_none"
    )]
    pub rebuilt_at: Option<Timestamp>,
    // 只记录恢复时无法核实的完整引用。缺边的直接与间接依赖方均禁止读取。
    #[serde(
        default,
        deserialize_with = "unique_set",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub unresolved: BTreeSet<StorePath>,
    // 能识别哈希但没有可信清单的私有路径不生成伪造的索引条目，也不能改用官方证明。
    #[serde(
        default,
        deserialize_with = "unique_set",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub unverified: BTreeSet<StoreHash>,
    // 缺失正文但原始内容仍有签名依据。修复时允许重压缩，不允许更换 NAR 或引用。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub missing_content: BTreeMap<StoreHash, SignedFingerprint>,
    #[serde(deserialize_with = "unique_tree")]
    pub uploads: BTreeMap<StoreHash, Timestamp>,
    // 冻结时未知服务端提交时刻。按同一批次的时间关联生产清单，None 指包含本账本的清单。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub pending_commits: BTreeMap<Timestamp, Option<NarDigest>>,
    // 私有路径递归引用的官方证明与账本一同切换，不占私有归档或保留时间。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub official: BTreeMap<StoreHash, OfficialEvidence>,
    // v3 以路径清单摘要为键。不同路径可共享正文，重压缩后旧版本仍可独立追溯。
    #[serde(deserialize_with = "unique_tree")]
    pub manifests: BTreeMap<NarDigest, ManagedArchive>,
    // 只保留已退出索引、待确认删除归档的路径，供后续批次和失败重试追溯。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub retired_paths: BTreeMap<NarDigest, StorePath>,
    // 仅替换生产入口时添加原摘要。无标签不能证明曾经生效过。
    #[serde(
        default,
        deserialize_with = "unique_set",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub history: BTreeSet<NarDigest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub isolated: BTreeMap<StoreHash, Isolation>,
    // 独立任务直接修复后，首次参与统一发布仍须做实物验收。
    #[serde(
        default,
        deserialize_with = "unique_set",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub repaired: BTreeSet<StoreHash>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub retries: BTreeMap<SnapshotId, Retry>,
}

/// 清理索引与回收孤立 NAR 共用相同的保留期限和溢出校验。
pub fn retention_cutoff(now: UtcDateTime, days: u64) -> Result<UtcDateTime, CoreError> {
    if days == 0 {
        return Err(invalid(ledger_error::ZeroDays2.build()));
    }
    let days = i32::try_from(days)
        .map_err(|_| invalid(ledger_error::DaysOverflow2 { value: days }.build()))?;
    SignedDuration::DAY
        .checked_mul(days)
        .and_then(|window| now.checked_sub(window))
        .ok_or_else(|| invalid(ledger_error::CutoffOverflow2.build()))
}

impl UploadLedgerDraft {
    pub fn finish(self) -> Result<UploadLedger, CoreError> {
        self.try_into().attach()
    }

    fn empty(
        repo: Repository,
        registry: RegistryHost,
        now: UtcDateTime,
    ) -> Result<Self, CoreError> {
        Ok(Self {
            version: Version,
            repo,
            registry,
            updated: Timestamp::precise(now).context(core_error::Type2)?,
            rebuilt_at: None,
            unresolved: BTreeSet::new(),
            unverified: BTreeSet::new(),
            missing_content: BTreeMap::new(),
            uploads: BTreeMap::new(),
            pending_commits: BTreeMap::new(),
            official: BTreeMap::new(),
            manifests: BTreeMap::new(),
            retired_paths: BTreeMap::new(),
            history: BTreeSet::new(),
            isolated: BTreeMap::new(),
            repaired: BTreeSet::new(),
            retries: BTreeMap::new(),
        })
    }

    fn validate(&self) -> Result<(), CoreError> {
        let mut errors = Vec::new();
        if self.uploads.len().checked_add(self.retired_paths.len()) != Some(self.manifests.len()) {
            errors.push(invalid(
                ledger_error::ManifestScope2 {
                    manifests: self.manifests.len(),
                    uploads: self.uploads.len(),
                    retired: self.retired_paths.len(),
                }
                .build(),
            ));
        }
        let mut sizes = HashMap::new();
        for archive in self.manifests.values() {
            if sizes
                .insert(&archive.nar_digest, archive.compressed_size)
                .is_some_and(|old| old != archive.compressed_size)
            {
                errors.push(invalid(
                    ledger_error::ArchiveConflict2 {
                        digest: archive.nar_digest.clone(),
                    }
                    .build(),
                ));
            }
        }
        for (hash, proof) in &self.missing_content {
            if !self.unverified.contains(hash) || proof.path().hash() != hash {
                errors.push(invalid(
                    ledger_error::FingerprintMismatch2 { hash: hash.clone() }.build(),
                ));
            }
        }
        for (key, proof) in &self.official {
            let actual = proof.store_path.hash();
            if actual != key {
                errors.push(invalid(
                    ledger_error::OfficialKey2 {
                        key: key.clone(),
                        actual: actual.clone(),
                    }
                    .build(),
                ));
            }
            if self.uploads.contains_key(key) {
                errors.push(invalid(
                    ledger_error::OfficialConflict2 { hash: key.clone() }.build(),
                ));
            }
        }
        for hash in &self.unverified {
            if self.uploads.contains_key(hash) || self.official.contains_key(hash) {
                errors.push(invalid(
                    ledger_error::Unverified2 { hash: hash.clone() }.build(),
                ));
            }
        }
        for hash in self.isolated.keys() {
            if !self.uploads.contains_key(hash) {
                errors.push(invalid(
                    ledger_error::Isolated2 { hash: hash.clone() }.build(),
                ));
            }
        }
        for hash in &self.repaired {
            if !self.uploads.contains_key(hash) || self.isolated.contains_key(hash) {
                errors.push(invalid(
                    ledger_error::Repaired2 { hash: hash.clone() }.build(),
                ));
            }
        }
        let batches = self
            .uploads
            .values()
            .chain(&self.rebuilt_at)
            .collect::<HashSet<_>>();
        for at in &batches {
            if at.utc() > self.updated.utc() {
                errors.push(invalid(
                    ledger_error::TimeOrder2 {
                        time: (*at).clone(),
                    }
                    .build(),
                ));
            }
        }
        for (at, source) in &self.pending_commits {
            if !batches.contains(at)
                || match source {
                    Some(previous) => !self.history.contains(previous),
                    None => at != &self.updated,
                }
            {
                errors.push(invalid(ledger_error::Pending2 { time: at.clone() }.build()));
            }
        }
        for digest in self.retired_paths.keys() {
            if !self.manifests.contains_key(digest) {
                errors.push(invalid(
                    ledger_error::UnknownManifest2 {
                        digest: digest.clone(),
                    }
                    .build(),
                ));
            }
        }
        checked(errors).attach()
    }

    /// 仅发布和重建登记批次。已被更新覆盖的时间无需追踪，避免随历史提交数增长。
    pub fn track_publication(&mut self, batch: Timestamp) {
        let referenced = self
            .uploads
            .values()
            .chain(&self.rebuilt_at)
            .collect::<HashSet<_>>();
        self.pending_commits.entry(batch).or_insert(None);
        self.pending_commits.retain(|at, _| referenced.contains(at));
    }

    fn add_official_edges<Edges: FromIterator<StoreHash>>(
        &self,
        graph: &mut HashMap<StoreHash, Edges>,
    ) -> Result<(), CoreError> {
        // 官方节点自身不续期，但引用链可能再次进入私有缓存。
        for (hash, proof) in &self.official {
            if proof.store_path.hash() != hash {
                return Err(invalid(
                    ledger_error::OfficialKey2 {
                        key: hash.clone(),
                        actual: proof.store_path.hash().clone(),
                    }
                    .build(),
                ));
            }
            let children = proof
                .references
                .iter()
                .map(|name| name.hash().clone())
                .collect();
            if graph.insert(hash.clone(), children).is_some() {
                return Err(invalid(
                    ledger_error::OfficialConflict2 { hash: hash.clone() }.build(),
                ));
            }
        }
        Ok(())
    }

    /// 新上传与复用条目一并刷新，并沿所有平台的私有引用图覆盖依赖。
    pub fn refresh_closure<'a>(
        &mut self,
        entries: impl IntoIterator<Item = (&'a StoreHash, &'a IndexEntry)>,
        observed: &HashSet<StoreHash>,
        now: UtcDateTime,
    ) -> Result<(), CoreError> {
        let batch = Timestamp::precise(now).context(core_error::Type2)?;
        let mut graph: HashMap<StoreHash, HashSet<StoreHash>> = HashMap::new();
        for (hash, entry) in entries {
            if entry.narinfo_meta.store_path.hash() != hash {
                return Err(invalid(
                    ledger_error::EntryMismatch2 { hash: hash.clone() }.build(),
                ));
            }
            graph
                .entry(hash.clone())
                .or_default()
                .extend(entry.narinfo_meta.reference_hashes());
        }
        if let Some(hash) = observed.iter().find(|hash| !graph.contains_key(*hash)) {
            return Err(invalid(
                ledger_error::MissingObserved2 { hash: hash.clone() }.build(),
            ));
        }
        self.add_official_edges(&mut graph).attach()?;
        let mut visited = HashSet::new();
        let mut queue: VecDeque<_> = observed.iter().cloned().collect();
        while let Some(hash) = queue.pop_front() {
            if !visited.insert(hash.clone()) {
                continue;
            }
            if let Some(dependencies) = graph.get(&hash) {
                queue.extend(
                    dependencies
                        .iter()
                        .filter(|dep| graph.contains_key(*dep))
                        .cloned(),
                );
            }
            if self.official.contains_key(&hash) {
                continue;
            }
            if self
                .uploads
                .get(&hash)
                .is_none_or(|value| value.utc() < now)
            {
                self.uploads.insert(hash, batch.clone());
            }
        }
        if self.updated.utc() < now {
            self.updated = batch.clone();
        }
        // 维护检查点可能比本批冻结时间更晚。按实际写入 uploads 的时间关联服务端提交。
        self.track_publication(batch);
        Ok(())
    }

    /// 待提交批次校正以后才可据此回收。借用期间不能再改动草稿。
    pub fn checked(&self) -> Result<CheckedLedger<'_>, CoreError> {
        self.validate().attach()?;
        Ok(CheckedLedger(self))
    }
}

#[must_use]
pub struct CheckedLedger<'a>(&'a UploadLedgerDraft);

impl CheckedLedger<'_> {
    pub fn expired_hashes<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a StoreHash, &'a IndexEntry)>,
        days: u64,
        now: UtcDateTime,
    ) -> Result<HashSet<StoreHash>, CoreError> {
        let ledger = self.0;
        let cutoff = retention_cutoff(now, days).attach()?;
        let mut expired = HashSet::new();
        let mut graph = HashMap::new();
        let mut pending = Vec::new();
        let mut manifests = HashSet::new();
        for (hash, entry) in entries {
            let timestamp = ledger.uploads.get(hash).ok_or_else(|| {
                invalid(ledger_error::MissingTimestamp2 { hash: hash.clone() }.build())
            })?;
            if entry.narinfo_meta.store_path.hash() != hash || graph.contains_key(hash) {
                return Err(invalid(
                    ledger_error::EntryMismatch2 { hash: hash.clone() }.build(),
                ));
            }
            let proof = entry.manifest.as_ref().ok_or_else(|| {
                invalid(ledger_error::MissingArchive2 { hash: hash.clone() }.build())
            })?;
            if ledger.retired_paths.contains_key(&proof.digest) || !manifests.insert(&proof.digest)
            {
                return Err(invalid(
                    ledger_error::ManifestConflict2 {
                        digest: proof.digest.clone(),
                    }
                    .build(),
                ));
            }
            if ledger.manifests.get(&proof.digest).is_none_or(|archive| {
                archive.nar_digest != entry.nar_digest
                    || Some(archive.compressed_size) != entry.narinfo_meta.file_size
            }) {
                return Err(invalid(
                    ledger_error::MissingArchive2 { hash: hash.clone() }.build(),
                ));
            }
            if timestamp.utc() < cutoff {
                expired.insert(hash.clone());
            } else {
                pending.push(hash.clone());
            }
            graph.insert(hash.clone(), entry.narinfo_meta.reference_hashes());
        }
        if let Some(hash) = ledger
            .uploads
            .keys()
            .find(|hash| !graph.contains_key(*hash))
        {
            return Err(invalid(
                ledger_error::EntryMismatch2 { hash: hash.clone() }.build(),
            ));
        }
        // 从全部有效路径出发，包括途经官方证明又回到私有路径的边。仅旧环没有有效入口。
        ledger.add_official_edges(&mut graph).attach()?;
        while let Some(hash) = pending.pop() {
            expired.remove(&hash);
            if let Some(children) = graph.remove(&hash) {
                pending.extend(children);
            }
        }
        Ok(expired)
    }
}

fn invalid(details: LedgerError) -> CoreError {
    details.context(core_error::InvalidLedger2)
}

#[cfg(test)]
mod tests {
    use serde_json::to_string;

    use super::*;
    use crate::{
        IndexEntryFields, NarInfoFields, NarInfoMeta, OfficialEvidenceFields, PathManifest,
        SystemArch, fixtures::origin, json::from_str, timestamp,
    };

    fn hash(id: u8) -> StoreHash {
        StoreHash::parse(&format!("{id:032}")).unwrap()
    }
    fn entry(id: u8, refs: &[u8]) -> (StoreHash, IndexEntry) {
        entry_with_body(id, refs, id)
    }

    fn entry_with_body(id: u8, refs: &[u8], body: u8) -> (StoreHash, IndexEntry) {
        (
            hash(id),
            IndexEntry::try_from(IndexEntryFields {
                manifest: Some(
                    PathManifest::try_new(
                        NarDigest::new_sha256(&format!("{:064x}", id.checked_add(10).unwrap())).unwrap(),
                        "fixture:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".into(),
                    )
                    .unwrap(),
                ),
                name: format!("pkg-{id}"),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta::from(NarInfoFields {
                    file_size:Some(50.try_into().unwrap()),
                    references: refs.iter().map(|value|format!("{}-pkg-{value}",hash(*value)).parse().unwrap()).collect(),
                    ..NarInfoFields::new(
                        format!("/nix/store/{}-pkg-{id}",hash(id)).parse().unwrap(),
                        format!("pkg-{id}.nar").parse().unwrap(),
                        format!("sha256:{body:064x}").parse().unwrap()
                    )
                }),
                nar_digest: NarDigest::new_sha256(&format!("{body:064x}")).unwrap(),
                nar_size: 100.try_into().unwrap(),
                added: "2020-01-01T00:00:00Z".parse().unwrap(),
                origin: Some(origin(1,"build")),
            })
            .unwrap(),
        )
    }
    fn time(day: u32) -> UtcDateTime {
        timestamp::parse(&format!("2026-12-{day:02}T00:00:00Z")).unwrap()
    }
    fn ledger(entries: &[(StoreHash, IndexEntry)]) -> UploadLedgerDraft {
        let mut ledger = UploadLedger::new("test/cache".into(), "ghcr.io".into(), time(1))
            .unwrap()
            .into_draft();
        for (hash, entry) in entries {
            ledger
                .uploads
                .insert(hash.clone(), Timestamp::precise(time(1)).unwrap());
            ledger.manifests.insert(
                entry.manifest.as_ref().unwrap().digest.clone(),
                ManagedArchive::try_new(entry.nar_digest.clone(), 50).unwrap(),
            );
        }
        ledger
    }
    #[test]
    fn missing_content_requires_a_signature_and_the_same_unverified_path() {
        let mut ledger = ledger(&[]);
        let (hash, entry) = entry(1, &[2]);
        ledger.missing_content.insert(
            hash.clone(),
            SignedFingerprint::try_new(entry.fingerprint(), "fixture:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".into())
                .unwrap(),
        );
        assert!(ledger.checked().is_err());
        ledger.unverified.insert(hash.clone());
        assert!(ledger.checked().is_ok());
        assert!(SignedFingerprint::try_new(entry.fingerprint(), String::new()).is_err());
        assert!(SignedFingerprint::try_new("1;invalid".into(), "cache:sig".into()).is_err());
    }

    #[test]
    fn conflicting_official_path_blocks_refresh_and_collection() {
        let entries = vec![entry(1, &[2]), entry(2, &[])];
        let mut ledger = ledger(&entries);
        // 同一哈希的官方记录不可覆盖私有引用边，避免回收时误删仍被保护的依赖。
        ledger.official.insert(
            hash(1),
            OfficialEvidence::try_from(OfficialEvidenceFields {
                store_path: entries[0].1.narinfo_meta.store_path.clone(),
                nar_hash: entries[0].1.narinfo_meta.nar_hash.clone(),
                nar_size: entries[0].1.nar_size,
                references: vec![],
                signature: "cache.nixos.org-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".parse().unwrap(),
            })
            .unwrap(),
        );
        let graph = || entries.iter().map(|(hash, entry)| (hash, entry));
        assert!(
            ledger
                .checked()
                .and_then(|view| view.expired_hashes(graph(), 3, time(9)))
                .is_err()
        );
        assert!(
            ledger
                .refresh_closure(graph(), &HashSet::from([hash(1)]), time(9))
                .is_err()
        );
    }

    #[test]
    fn exhaustive_private_and_official_reachability() {
        // 两条私有路径和一条官方路径。每行的三个位表示指向三条路径的边。
        let ids = [1u8, 2, 3];
        let subsets = (0u8..8)
            .map(|mask| {
                ids.into_iter()
                    .zip([1, 2, 4])
                    .filter_map(|(id, bit)| (mask & bit != 0).then_some(id))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        for a in &subsets {
            for b in &subsets {
                for c in &subsets {
                    let edges = [(1, a), (2, b), (3, c)];
                    let edge = |from: u8, to: u8| {
                        edges
                            .iter()
                            .any(|(id, refs)| *id == from && refs.contains(&to))
                    };
                    let (_, official) = entry(3, c);
                    let proof=OfficialEvidence::try_from(OfficialEvidenceFields {
                        store_path: official.narinfo_meta.store_path.clone(),
                        nar_hash: official.narinfo_meta.nar_hash.clone(),
                        nar_size: official.nar_size,
                        references: official.narinfo_meta.references.clone(),
                        signature: "cache.nixos.org-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".parse().unwrap(),
                    }).unwrap();
                    for body in [1, 2] {
                        let entries = [entry(1, a), entry_with_body(2, b, body)];
                        let graph = || entries.iter().map(|(hash, entry)| (hash, entry));
                        let mut initial = ledger(&entries);
                        initial.official.insert(hash(3), proof.clone());
                        for roots in subsets.iter().take(4) {
                            // 三个节点的最短简单路径至多两条边，独立于生产代码的工作队列。
                            let reachable = |to| {
                                roots.iter().any(|&from| {
                                    from == to
                                        || edge(from, to)
                                        || ids
                                            .into_iter()
                                            .any(|mid| edge(from, mid) && edge(mid, to))
                                })
                            };
                            let mut gc = initial.clone();
                            let observed = roots.iter().copied().map(hash).collect::<HashSet<_>>();
                            gc.updated = Timestamp::precise(time(9)).unwrap();
                            for root in &observed {
                                gc.uploads.insert(root.clone(), gc.updated.clone());
                            }
                            let before = gc.uploads.clone();
                            let expired = gc
                                .checked()
                                .unwrap()
                                .expired_hashes(graph(), 3, time(9))
                                .unwrap();
                            assert_eq!(gc.uploads, before);
                            let mut publication = initial.clone();
                            publication
                                .refresh_closure(graph(), &observed, time(9))
                                .unwrap();
                            assert!(!publication.uploads.contains_key(&hash(3)));
                            for (id, (key, entry)) in [1, 2].into_iter().zip(&entries) {
                                assert_eq!(
                                    expired.contains(key),
                                    !reachable(id),
                                    "{edges:?} {roots:?}"
                                );
                                let day = if reachable(id) { 9 } else { 1 };
                                assert_eq!(publication.uploads[key].utc(), time(day));
                                let protected = graph().any(|(k, other)| {
                                    !expired.contains(k) && other.nar_digest == entry.nar_digest
                                });
                                assert_eq!(
                                    protected,
                                    reachable(id) || body == 1 && !roots.is_empty()
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn reusing_a_root_refreshes_private_dependencies_without_changing_content() {
        let entries = vec![entry(1, &[2]), entry(2, &[]), entry(3, &[])];
        let before = entries.clone();
        let mut ledger = ledger(&entries);
        ledger
            .refresh_closure(
                entries.iter().map(|(hash, entry)| (hash, entry)),
                &HashSet::from([hash(1)]),
                time(9),
            )
            .unwrap();
        assert_eq!(
            ledger
                .checked()
                .unwrap()
                .expired_hashes(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    7,
                    time(9)
                )
                .unwrap(),
            HashSet::from([hash(3)])
        );
        assert_eq!(entries, before);
    }
    #[test]
    fn timestamp_offset_and_fraction_survive_retention_checks() {
        let entries = vec![entry(1, &[])];
        let mut ledger = ledger(&entries);
        let original = "2026-12-01T08:00:00.123400+08:00";
        ledger.updated = original.parse().unwrap();
        ledger.uploads.insert(hash(1), original.parse().unwrap());
        let boundary = timestamp::parse("2026-12-08T00:00:00.123400Z").unwrap();
        assert!(
            ledger
                .checked()
                .unwrap()
                .expired_hashes(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    7,
                    boundary
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(ledger.updated, original);
        assert_eq!(ledger.uploads[&hash(1)], original);
        let later = boundary.checked_add(SignedDuration::NANOSECOND).unwrap();
        assert_eq!(
            ledger
                .checked()
                .unwrap()
                .expired_hashes(entries.iter().map(|(hash, entry)| (hash, entry)), 7, later)
                .unwrap(),
            HashSet::from([hash(1)])
        );
        for days in [0, u64::MAX, u64::try_from(i32::MAX).expect("正数上限")] {
            assert!(
                ledger
                    .checked()
                    .unwrap()
                    .expired_hashes(
                        entries.iter().map(|(hash, entry)| (hash, entry)),
                        days,
                        boundary
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn earlier_publication_after_gc_keeps_the_batch_until_server_confirmation() {
        use std::slice::from_ref;
        let first = entry(1, &[]);
        let mut draft = ledger(from_ref(&first));
        draft.uploads.clear();
        draft.updated = Timestamp::precise(time(5)).unwrap();
        let at = Timestamp::precise(time(1)).unwrap();
        draft
            .refresh_closure([(&first.0, &first.1)], &HashSet::from([hash(1)]), at.utc())
            .unwrap();
        assert_eq!(draft.updated.utc(), time(5));
        assert_eq!(draft.uploads[&hash(1)], at);
        assert_eq!(draft.pending_commits.get(&at), Some(&None));

        // 冻结清单在写入时绑定当前批次，后续发布把它转为历史清单，直到 GC 读取服务端时间。
        draft.updated = at.clone();
        let mut next = draft.finish().unwrap().into_draft();
        let digest = NarDigest::new_sha256(&"a".repeat(64)).unwrap();
        *next.pending_commits.get_mut(&at).unwrap() = Some(digest.clone());
        next.history.insert(digest.clone());
        let second = entry(2, &[]);
        next.manifests.extend(ledger(from_ref(&second)).manifests);
        next.refresh_closure(
            [(&first.0, &first.1), (&second.0, &second.1)],
            &HashSet::from([hash(2)]),
            time(1).checked_add(SignedDuration::minutes(10)).unwrap(),
        )
        .unwrap();
        let committed = next.finish().unwrap();
        assert_eq!(committed.pending_commits[&at].as_ref(), Some(&digest));
        assert_eq!(
            committed.pending_commits.get(&committed.updated),
            Some(&None)
        );
    }

    #[test]
    fn exact_seven_day_boundary_is_retained_and_old_refresh_cannot_roll_back_time() {
        let entries = vec![entry(1, &[])];
        let mut ledger = ledger(&entries);
        assert!(
            ledger
                .checked()
                .unwrap()
                .expired_hashes(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    7,
                    time(8)
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            ledger
                .checked()
                .unwrap()
                .expired_hashes(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    7,
                    time(9)
                )
                .unwrap(),
            HashSet::from([hash(1)])
        );
        ledger
            .refresh_closure(
                entries.iter().map(|(hash, entry)| (hash, entry)),
                &HashSet::from([hash(1)]),
                time(9),
            )
            .unwrap();
        ledger
            .refresh_closure(
                entries.iter().map(|(hash, entry)| (hash, entry)),
                &HashSet::from([hash(1)]),
                time(2),
            )
            .unwrap();
        assert_eq!(ledger.updated, Timestamp::precise(time(9)).unwrap());
        assert_eq!(
            ledger.uploads[&hash(1)],
            Timestamp::precise(time(9)).unwrap()
        );
        assert!(
            ledger
                .checked()
                .unwrap()
                .expired_hashes(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    0,
                    time(9)
                )
                .is_err()
        );
    }
    #[test]
    fn corrupted_or_incomplete_ledger_cannot_authorize_collection() {
        let entries = vec![entry(1, &[2]), entry(2, &[])];
        let mut ledger = ledger(&entries);
        ledger.updated = Timestamp::precise(time(9)).unwrap();
        ledger
            .uploads
            .insert(hash(1), Timestamp::precise(time(9)).unwrap());
        assert!(
            ledger
                .checked()
                .unwrap()
                .expired_hashes(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    7,
                    time(9)
                )
                .unwrap()
                .is_empty()
        );
        ledger.uploads.remove(&hash(2));
        assert!(ledger.checked().is_err());
        assert!(
            ledger
                .refresh_closure(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    &HashSet::from([hash(3)]),
                    time(9)
                )
                .is_err()
        );
    }
    #[test]
    fn omitted_and_pending_paths_survive_roundtrip() {
        let entries = vec![entry(1, &[])];
        let original = ledger(&entries);
        let raw = to_string(&original.clone().finish().unwrap()).unwrap();
        assert!(!raw.contains("retired_paths"));
        let restored: UploadLedger = from_str(&raw).unwrap();
        assert_eq!(restored.into_draft(), original);
        let mut pending = original;
        pending.uploads.clear();
        pending.retired_paths.insert(
            entries[0].1.manifest.as_ref().unwrap().digest.clone(),
            entries[0].1.narinfo_meta.store_path.clone(),
        );
        let pending = pending.finish().unwrap();
        assert_eq!(
            from_str::<UploadLedger>(&to_string(&pending).unwrap()).unwrap(),
            pending
        );
    }

    #[test]
    fn pending_paths_cannot_reference_unknown_archives_or_inject_log_lines() {
        let entries = vec![entry(1, &[])];
        let mut pending = ledger(&entries);
        for path in [
            "/nix/store/invalid",
            "/tmp/not-store",
            &format!("/nix/store/{}-bad\nname", hash(1)),
        ] {
            assert!(StorePath::parse(path).is_err());
        }
        pending.retired_paths.insert(
            entries[0].1.manifest.as_ref().unwrap().digest.clone(),
            entries[0].1.narinfo_meta.store_path.clone(),
        );
        pending.manifests.clear();
        assert!(pending.checked().is_err());
    }

    #[test]
    fn tickets_validate_origin_in_drafts_and_wire_data_but_expire_at_use_time() {
        let run = RunId::try_from(42).unwrap();
        let attempt = RunAttempt::try_from(1).unwrap();
        let start = FrozenAt::try_from(time(1).unix_timestamp()).unwrap();
        let expiry = ExpiresAt::try_from(time(2).unix_timestamp()).unwrap();
        assert!(
            Retry::try_new(
                run,
                BuildRound::try_from(2).unwrap(),
                attempt,
                start,
                expiry
            )
            .is_err()
        );
        let ticket = Retry::try_new(
            run,
            BuildRound::try_from(1).unwrap(),
            attempt,
            start,
            expiry,
        )
        .unwrap();
        assert!(!ticket.active(time(1).checked_sub(SignedDuration::SECOND).unwrap()));
        assert!(ticket.active(time(1)));
        assert!(!ticket.active(time(2)));
        let projection = to_string(&ticket.snapshot()).unwrap();
        assert!(
            from_str::<SnapshotRetry>(&projection.replace(r#""round":"1""#, r#""round":"2""#))
                .is_err()
        );
        assert_eq!(
            from_str::<SnapshotRetry>(&projection).unwrap(),
            ticket.snapshot()
        );
        let mut draft = ledger(&[]);
        let id = SnapshotId::try_from("1".repeat(64)).unwrap();
        draft.retries.insert(id.clone(), ticket);
        let checked = draft.finish().unwrap();
        let raw = to_string(&checked).unwrap();
        assert_eq!(from_str::<UploadLedger>(&raw).unwrap(), checked);
        for invalid in [
            raw.replace(id.as_str(), ""),
            raw.replace(id.as_str(), &"A".repeat(64)),
            raw.replace(r#""round":1"#, r#""round":2"#),
            raw.replace(r#""attempt":1"#, r#""attempt":0"#),
            raw.replace(&start.get().to_string(), &i64::MAX.to_string()),
            raw.replace(r#""claimed":false"#, r#""claimed":false,"extra":1"#),
            raw.replacen('{', r#"{"rebuilt_at":null,"#, 1),
            raw.replacen('{', r#"{"unknown":true,"#, 1),
            raw.replacen(
                '{',
                &format!(r#"{{"unverified":["{}","{}"],"#, hash(1), hash(1)),
                1,
            ),
        ] {
            assert!(from_str::<UploadLedger>(&invalid).is_err(), "{invalid}");
        }
        let claimed = checked.retries[&id].clone().claim();
        assert!(claimed.claimed());
        assert_eq!(claimed.snapshot(), checked.retries[&id].snapshot());
    }

    #[test]
    fn official_map_key_must_match_the_proof_before_writing_or_accepting_a_ledger() {
        let mut draft = ledger(&[]);
        let (key, entry) = entry(1, &[]);
        let proof = OfficialEvidence::try_from(OfficialEvidenceFields {
            store_path: entry.narinfo_meta.store_path.clone(),
            nar_hash: entry.narinfo_meta.nar_hash.clone(),
            nar_size: entry.nar_size,
            references: Vec::new(),
            signature: format!("cache.nixos.org-1:{}==", "A".repeat(86))
                .parse()
                .unwrap(),
        })
        .unwrap();
        draft.official.insert(hash(2), proof.clone());
        let raw = to_string(&draft).unwrap();
        assert!(matches!(
            draft.clone().finish(),
            Err(CoreError::InvalidLedger {
                source: LedgerError::OfficialKey { .. },
                ..
            })
        ));
        assert!(from_str::<UploadLedger>(&raw).is_err());
        draft.official.clear();
        draft.official.insert(key.clone(), proof);
        let checked = draft.clone().finish().unwrap();
        assert_eq!(
            from_str::<UploadLedger>(&to_string(&checked).unwrap()).unwrap(),
            checked
        );
        draft.unverified.insert(key);
        assert!(draft.finish().is_err());
    }

    #[test]
    fn unrelated_ledger_failures_are_reported_together_on_finish_and_read() {
        let entries = [entry(1, &[])];
        let mut draft = ledger(&entries);
        draft.rebuilt_at = Some(Timestamp::precise(time(2)).unwrap());
        draft
            .pending_commits
            .insert(Timestamp::precise(time(3)).unwrap(), None);
        draft.isolated.insert(hash(1), Isolation::Manifest);
        draft.isolated.insert(hash(2), Isolation::Archive);
        draft.repaired.insert(hash(1));
        draft.unverified.insert(hash(1));
        draft.manifests.clear();
        let raw = to_string(&draft).unwrap();
        let Err(CoreError::Validation { source: errors, .. }) = draft.finish() else {
            panic!("应逐项保留独立失败")
        };
        assert_eq!(errors.errors().len(), 6);
        assert!(from_str::<UploadLedger>(&raw).is_err());
    }

    #[test]
    fn pending_batches_and_shared_archive_sizes_are_checked() {
        let entries = [entry(1, &[]), entry(2, &[])];
        let mut draft = ledger(&entries);
        let previous = entries[0].1.nar_digest.clone();
        draft
            .pending_commits
            .insert(draft.updated.clone(), Some(previous.clone()));
        assert!(draft.clone().finish().is_err());
        draft.history.insert(previous.clone());
        let mut checked = draft.clone().finish().unwrap();
        assert!(
            checked
                .set_updated(time(1).checked_sub(SignedDuration::SECOND).unwrap())
                .is_err()
        );
        assert_eq!(checked.updated, draft.updated);
        let second = entries[1].1.manifest.as_ref().unwrap().digest.clone();
        draft
            .manifests
            .insert(second, ManagedArchive::try_new(previous, 51).unwrap());
        assert!(draft.finish().is_err());
        let mut draft = ledger(&entries);
        draft.manifests.insert(
            entries[0].1.manifest.as_ref().unwrap().digest.clone(),
            ManagedArchive::try_new(entries[0].1.nar_digest.clone(), 51).unwrap(),
        );
        assert!(
            draft
                .checked()
                .and_then(|view| view.expired_hashes(
                    entries.iter().map(|(h, e)| (h, e)),
                    7,
                    time(9)
                ))
                .is_err()
        );
    }
}
