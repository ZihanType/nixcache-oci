// 上传时间与内容分片分开记录；仅成功发布刷新，GC 不依赖永久保留根。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    ops::Deref,
};

use serde::{Deserialize, Serialize};
use time::{SignedDuration, UtcDateTime};

use crate::{
    CoreError, IndexEntry, IndexError, LedgerError, NarDigest, RunAttempt, RunId, StoreHash,
    maps::unique_tree,
    metadata::OfficialEvidence,
    signature::fingerprint,
    timestamp,
    types::{valid_repository, valid_text},
    validate_store_path,
};

pub const UPLOAD_LEDGER_VERSION: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "ArchiveFields")]
pub struct ManagedArchive(ArchiveFields);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ArchiveFields {
    pub nar_digest: NarDigest,
    pub compressed_size: u64,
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
        Self::try_new(fields.nar_digest, fields.compressed_size)
    }
}

impl ManagedArchive {
    pub fn try_new(nar_digest: NarDigest, compressed_size: u64) -> Result<Self, CoreError> {
        if compressed_size == 0 {
            return Err(invalid(LedgerError::ZeroSize(nar_digest)));
        }
        Ok(Self(ArchiveFields {
            nar_digest,
            compressed_size,
        }))
    }
}

/// 已有可信 Nix 签名但缺少正文，不能据此补签压缩绑定或提供读取。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "FingerprintFields")]
pub struct SignedFingerprint(FingerprintFields);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct FingerprintFields {
    pub fingerprint: String,
    pub signature: String,
}

impl Deref for SignedFingerprint {
    type Target = FingerprintFields;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<FingerprintFields> for SignedFingerprint {
    type Error = CoreError;
    fn try_from(input: FingerprintFields) -> Result<Self, Self::Error> {
        if !valid_text(&input.signature) {
            return Err(invalid(LedgerError::Signature));
        }
        // Nix v1 指纹依次为版本、路径、原始散列、原始大小和逗号分隔的引用。
        let bad = || invalid(LedgerError::Fingerprint);
        let mut parts = input.fingerprint.split(';');
        let path = parts.nth(1).ok_or_else(bad)?;
        let hash = parts.next().ok_or_else(bad)?;
        let size = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
        let references = parts.next().ok_or_else(bad)?;
        let refs = references
            .split_terminator(',')
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if fingerprint(path, hash, size, &refs).as_ref() != Some(&input.fingerprint) {
            return Err(bad());
        }
        Ok(Self(input))
    }
}

impl SignedFingerprint {
    pub fn try_new(fingerprint: String, signature: String) -> Result<Self, CoreError> {
        FingerprintFields {
            fingerprint,
            signature,
        }
        .try_into()
    }

    fn path(&self) -> &str {
        self.fingerprint
            .split(';')
            .nth(1)
            .expect("已校验的 Nix v1 指纹包含路径")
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
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "i64")]
pub struct FrozenAt(i64);

impl TryFrom<i64> for FrozenAt {
    type Error = CoreError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        UtcDateTime::from_unix_timestamp(value)
            .map_err(|_| invalid(LedgerError::InvalidRetry(value)))?;
        Ok(Self(value))
    }
}

/// 同一冻结快照只能领取一次自动复验，领取和隔离都不刷新保留期。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Retry {
    pub run: RunId,
    pub round: RunAttempt,
    pub attempt: RunAttempt,
    pub frozen_at: FrozenAt,
    pub claimed: bool,
}

impl Retry {
    pub fn active(&self, now: UtcDateTime) -> bool {
        let start = UtcDateTime::from_unix_timestamp(self.frozen_at.0).expect("已校验快照冻结时间");
        now >= start && now - start < SignedDuration::DAY
    }
}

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
        draft.validate()?;
        Ok(Self(draft))
    }
}

impl UploadLedger {
    pub fn new(repo: String, registry: String, now: UtcDateTime) -> Result<Self, CoreError> {
        UploadLedgerDraft::empty(repo, registry, now).finish()
    }

    pub fn into_draft(self) -> UploadLedgerDraft {
        self.0
    }

    pub fn set_updated(&mut self, time: UtcDateTime) -> Result<(), CoreError> {
        let value = timestamp::precise_offset(time);
        if timestamp::parse(&value).is_none() {
            return Err(invalid(LedgerError::Timestamp(value)));
        }
        self.0.updated = value;
        Ok(())
    }
}

/// 发布、重建和回收过程中允许暂时不完整的改动。只有完成校验的账本可以写入 GHCR。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct UploadLedgerDraft {
    pub version: u32,
    pub repo: String,
    pub registry: String,
    pub updated: String,
    // 重建时剩余压缩版本和冲突副本也享有完整保留期，不以原始创建时间提前回收。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuilt_at: Option<String>,
    // 只记录恢复时无法核实的完整引用。缺边的直接与间接依赖方均禁止读取。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unresolved: BTreeSet<String>,
    // 能识别哈希但没有可信清单的私有路径不生成伪造的索引条目，也不能改用官方证明。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unverified: BTreeSet<StoreHash>,
    // 缺失正文但原始内容仍有签名依据。修复时允许重压缩，不允许更换 NAR 或引用。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub missing_content: BTreeMap<StoreHash, SignedFingerprint>,
    #[serde(deserialize_with = "unique_tree")]
    pub uploads: BTreeMap<StoreHash, String>,
    // 冻结时未知服务端提交时刻。按同一批次的时间关联生产清单，None 指包含本账本的清单。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub pending_commits: BTreeMap<String, Option<NarDigest>>,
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
    pub retired_paths: BTreeMap<NarDigest, String>,
    // 仅替换生产入口时添加原摘要。无标签不能证明曾经生效过。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub history: BTreeSet<NarDigest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub isolated: BTreeMap<StoreHash, Isolation>,
    // 独立任务直接修复后，首次参与统一发布仍须做实物验收。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub repaired: BTreeSet<StoreHash>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[serde(deserialize_with = "unique_tree")]
    pub retries: BTreeMap<String, Retry>,
}

/// 清理索引与回收孤立 NAR 共用相同的保留期限和溢出校验。
pub fn retention_cutoff(now: UtcDateTime, days: u64) -> Result<UtcDateTime, CoreError> {
    if days == 0 {
        return Err(invalid(LedgerError::ZeroDays));
    }
    let days = i32::try_from(days).map_err(|_| invalid(LedgerError::DaysOverflow(days)))?;
    now.checked_sub(SignedDuration::DAY * days)
        .ok_or_else(|| invalid(LedgerError::CutoffOverflow))
}

impl UploadLedgerDraft {
    pub fn finish(self) -> Result<UploadLedger, CoreError> {
        self.try_into()
    }

    fn empty(repo: String, registry: String, now: UtcDateTime) -> Self {
        Self {
            version: UPLOAD_LEDGER_VERSION,
            repo,
            registry,
            updated: timestamp::precise_offset(now),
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
        }
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.version != UPLOAD_LEDGER_VERSION
            || !valid_repository(&self.repo)
            || !valid_text(&self.registry)
            || timestamp::parse(&self.updated).is_none()
            || self
                .rebuilt_at
                .as_deref()
                .is_some_and(|at| timestamp::parse(at).is_none())
        {
            return Err(invalid(LedgerError::Header));
        }
        for (hash, proof) in &self.missing_content {
            if !self.unverified.contains(hash) || validate_store_path(proof.path())? != *hash {
                return Err(invalid(LedgerError::FingerprintMismatch(hash.clone())));
            }
        }
        for path in &self.unresolved {
            validate_store_path(path)?;
        }
        for timestamp in self.uploads.values().chain(self.pending_commits.keys()) {
            timestamp::parse(timestamp)
                .ok_or_else(|| invalid(LedgerError::Timestamp(timestamp.clone())))?;
        }
        for (digest, path) in &self.retired_paths {
            if !self.manifests.contains_key(digest) {
                return Err(invalid(LedgerError::UnknownManifest(digest.clone())));
            }
            validate_store_path(path)?;
        }
        Ok(())
    }

    /// 仅发布和重建登记批次。已被更新覆盖的时间无需追踪，避免随历史提交数增长。
    pub fn track_publication(&mut self) {
        let referenced = self
            .uploads
            .values()
            .chain(&self.rebuilt_at)
            .collect::<HashSet<_>>();
        self.pending_commits.insert(self.updated.clone(), None);
        self.pending_commits.retain(|at, _| referenced.contains(at));
    }

    fn add_official_edges<Edges: FromIterator<StoreHash>>(
        &self,
        graph: &mut HashMap<StoreHash, Edges>,
    ) -> Result<(), CoreError> {
        // 官方节点自身不续期，但引用链可能再次进入私有缓存。
        for (hash, proof) in &self.official {
            let children = proof
                .references
                .iter()
                .map(|name| validate_store_path(&format!("/nix/store/{name}")))
                .collect::<Result<_, _>>()?;
            if graph.insert(hash.clone(), children).is_some() {
                return Err(invalid(LedgerError::OfficialConflict(hash.clone())));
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
        let mut graph: HashMap<StoreHash, HashSet<StoreHash>> = HashMap::new();
        for (hash, entry) in entries {
            graph
                .entry(hash.clone())
                .or_default()
                .extend(entry.narinfo_meta.reference_hashes()?);
        }
        if let Some(hash) = observed.iter().find(|hash| !graph.contains_key(*hash)) {
            return Err(invalid(LedgerError::MissingObserved(hash.clone())));
        }
        self.add_official_edges(&mut graph)?;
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
            let current = self
                .uploads
                .get(&hash)
                .map(|value| {
                    timestamp::parse(value)
                        .ok_or_else(|| invalid(LedgerError::Timestamp(value.clone())))
                })
                .transpose()?;
            if current.is_none_or(|value| value < now) {
                self.uploads.insert(hash, timestamp::precise_offset(now));
            }
        }
        self.updated = timestamp::precise_offset(now);
        Ok(())
    }

    pub fn expired_hashes<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a StoreHash, &'a IndexEntry)>,
        days: u64,
        now: UtcDateTime,
    ) -> Result<HashSet<StoreHash>, CoreError> {
        self.validate()?;
        let cutoff = retention_cutoff(now, days)?;
        let mut expired = HashSet::new();
        let mut graph = HashMap::new();
        let mut pending = Vec::new();
        for (hash, entry) in entries {
            let timestamp = self
                .uploads
                .get(hash)
                .ok_or_else(|| invalid(LedgerError::MissingTimestamp(hash.clone())))?;
            if entry.manifest.as_ref().is_none_or(|proof| {
                self.manifests
                    .get(&proof.digest)
                    .is_none_or(|archive| archive.nar_digest != entry.nar_digest)
            }) {
                return Err(invalid(LedgerError::MissingArchive(hash.clone())));
            }
            if timestamp::parse(timestamp)
                .ok_or_else(|| invalid(LedgerError::Timestamp(timestamp.clone())))?
                < cutoff
            {
                expired.insert(hash.clone());
            } else {
                pending.push(hash.clone());
            }
            graph.insert(hash.clone(), entry.narinfo_meta.reference_hashes()?);
        }
        // 从全部有效路径出发，包括途经官方证明又回到私有路径的边。仅旧环没有有效入口。
        self.add_official_edges(&mut graph)?;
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
    CoreError::InvalidIndex {
        details: IndexError::Ledger(details),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::to_string;

    use super::*;
    use crate::{
        IndexEntryFields, NarInfoFields, NarInfoMeta, OfficialEvidenceFields, PathManifest,
        SystemArch, json::from_str,
    };

    fn hash(id: u8) -> StoreHash {
        StoreHash::parse(&format!("{id:032}")).unwrap()
    }
    fn entry(id: u8, refs: &[u8]) -> (StoreHash, IndexEntry) {
        (
            hash(id),
            IndexEntry::try_from(IndexEntryFields {
                manifest: Some(
                    PathManifest::try_new(
                        NarDigest::new_sha256(&format!("{:064x}", id + 10)).unwrap(),
                        "fixture:binding".into(),
                    )
                    .unwrap(),
                ),
                name: format!("pkg-{id}"),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta::try_from(NarInfoFields {
                    store_path: format!("/nix/store/{}-pkg-{id}", hash(id)),
                    nar_basename: format!("pkg-{id}.nar"),
                    nar_hash: format!("sha256:{id:064x}"),
                    references: refs
                        .iter()
                        .map(|value| format!("/nix/store/{}-pkg-{value}", hash(*value)))
                        .collect(),
                    ..Default::default()
                })
                .unwrap(),
                nar_digest: NarDigest::new_sha256(&format!("{id:064x}")).unwrap(),
                nar_size: 100,
                added: "2020-01-01T00:00:00Z".into(),
                origin: None,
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
                .insert(hash.clone(), timestamp::precise_offset(time(1)));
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
            SignedFingerprint::try_new(entry.fingerprint().unwrap(), "fixture:signature".into())
                .unwrap(),
        );
        assert!(ledger.validate().is_err());
        ledger.unverified.insert(hash.clone());
        assert!(ledger.validate().is_ok());
        assert!(SignedFingerprint::try_new(entry.fingerprint().unwrap(), String::new()).is_err());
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
                signature: "fixture:conflict".into(),
            })
            .unwrap(),
        );
        let graph = || entries.iter().map(|(hash, entry)| (hash, entry));
        assert!(ledger.expired_hashes(graph(), 3, time(9)).is_err());
        assert!(
            ledger
                .refresh_closure(graph(), &HashSet::from([hash(1)]), time(9))
                .is_err()
        );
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
        ledger.uploads.insert(hash(1), original.into());
        let boundary = timestamp::parse("2026-12-08T00:00:00.123400Z").unwrap();
        assert!(
            ledger
                .expired_hashes(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    7,
                    boundary
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(ledger.uploads[&hash(1)], original);
        let later = boundary + SignedDuration::NANOSECOND;
        assert_eq!(
            ledger
                .expired_hashes(entries.iter().map(|(hash, entry)| (hash, entry)), 7, later)
                .unwrap(),
            HashSet::from([hash(1)])
        );
        for days in [0, u64::MAX, i32::MAX as u64] {
            assert!(
                ledger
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
    fn exact_seven_day_boundary_is_retained_and_old_refresh_cannot_roll_back_time() {
        let entries = vec![entry(1, &[])];
        let mut ledger = ledger(&entries);
        assert!(
            ledger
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
        assert_eq!(ledger.uploads[&hash(1)], timestamp::precise_offset(time(9)));
        assert!(
            ledger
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
        ledger
            .uploads
            .insert(hash(1), timestamp::precise_offset(time(9)));
        assert!(
            ledger
                .expired_hashes(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    7,
                    time(9)
                )
                .unwrap()
                .is_empty()
        );
        ledger.uploads.remove(&hash(2));
        assert!(
            ledger
                .expired_hashes(
                    entries.iter().map(|(hash, entry)| (hash, entry)),
                    7,
                    time(9)
                )
                .is_err()
        );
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
            pending.retired_paths.insert(
                entries[0].1.manifest.as_ref().unwrap().digest.clone(),
                path.into(),
            );
            assert!(pending.validate().is_err());
        }
        pending.retired_paths.insert(
            entries[0].1.manifest.as_ref().unwrap().digest.clone(),
            entries[0].1.narinfo_meta.store_path.clone(),
        );
        pending.manifests.clear();
        assert!(pending.validate().is_err());
    }
}
