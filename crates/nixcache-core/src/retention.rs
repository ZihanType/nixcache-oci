// 上传时间与内容分片分开记录；仅成功发布刷新，GC 不依赖永久保留根。
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::{CoreError, IndexEntry, NarDigest, StoreHash};

pub const UPLOAD_LEDGER_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NarArtifact {
    pub manifest_digest: String,
    pub compressed_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UploadLedger {
    pub version: u32,
    pub repo: String,
    pub registry: String,
    pub updated: String,
    pub uploads: BTreeMap<StoreHash, String>,
    // 已退出索引但尚未确认删除的 NAR 仍保留记录，便于故障后重试。
    pub nars: BTreeMap<NarDigest, NarArtifact>,
    // 只保留已退出索引、待确认删除归档的路径，供后续批次和失败重试追溯。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub retired_paths: BTreeMap<NarDigest, BTreeSet<String>>,
}

impl UploadLedger {
    pub fn new(repo: String, registry: String, now: DateTime<Utc>) -> Self {
        Self {
            version: UPLOAD_LEDGER_VERSION,
            repo,
            registry,
            updated: now.to_rfc3339(),
            uploads: BTreeMap::new(),
            nars: BTreeMap::new(),
            retired_paths: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.version != UPLOAD_LEDGER_VERSION
            || self.repo.is_empty()
            || self.registry.is_empty()
            || DateTime::parse_from_rfc3339(&self.updated).is_err()
        {
            return Err(invalid("invalid upload ledger header"));
        }
        for timestamp in self.uploads.values() {
            DateTime::parse_from_rfc3339(timestamp)
                .map_err(|_| invalid("invalid upload timestamp"))?;
        }
        for artifact in self.nars.values() {
            NarDigest::parse(&artifact.manifest_digest)
                .map_err(|_| invalid("invalid NAR manifest digest"))?;
            if artifact.compressed_size == 0 {
                return Err(invalid("NAR artifact has no compressed size"));
            }
        }
        for (digest, paths) in &self.retired_paths {
            if !self.nars.contains_key(digest) {
                return Err(invalid("retired paths reference an unknown NAR"));
            }
            for path in paths {
                let valid = path
                    .strip_prefix("/nix/store/")
                    .and_then(|name| name.split_once('-'))
                    .is_some_and(|(hash, name)| {
                        StoreHash::parse(hash).is_ok()
                            && !name.is_empty()
                            && !name.contains('/')
                            && !name.chars().any(char::is_control)
                    });
                if !valid {
                    return Err(invalid("invalid retired store path"));
                }
            }
        }
        Ok(())
    }

    /// 新上传与复用条目一并刷新，并沿所有平台的私有引用图覆盖依赖。
    pub fn refresh_closure(
        &mut self,
        entries: &[(StoreHash, IndexEntry)],
        observed: &HashSet<StoreHash>,
        now: DateTime<Utc>,
    ) -> Result<(), CoreError> {
        let mut graph: HashMap<StoreHash, HashSet<StoreHash>> = HashMap::new();
        for (hash, entry) in entries {
            graph
                .entry(hash.clone())
                .or_default()
                .extend(entry.narinfo_meta.reference_hashes()?);
        }
        if observed.iter().any(|hash| !graph.contains_key(hash)) {
            return Err(invalid(
                "observed cache entry disappeared; capture again before publishing",
            ));
        }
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
            let current = self
                .uploads
                .get(&hash)
                .map(|value| DateTime::parse_from_rfc3339(value))
                .transpose()
                .map_err(|_| invalid("invalid upload timestamp"))?;
            if current.is_none_or(|value| value < now) {
                self.uploads.insert(hash, now.to_rfc3339());
            }
        }
        self.updated = now.to_rfc3339();
        Ok(())
    }

    pub fn expired_hashes(
        &self,
        entries: &[(StoreHash, IndexEntry)],
        days: u64,
        now: DateTime<Utc>,
    ) -> Result<HashSet<StoreHash>, CoreError> {
        self.validate()?;
        let days = i64::try_from(days).map_err(|_| invalid("retention days overflow"))?;
        let interval = Duration::try_days(days)
            .filter(|_| days > 0)
            .ok_or_else(|| invalid("retention days must be positive"))?;
        let cutoff = now
            .checked_sub_signed(interval)
            .ok_or_else(|| invalid("retention cutoff overflow"))?;
        let mut expired = HashSet::new();
        for (hash, entry) in entries {
            let timestamp = self
                .uploads
                .get(hash)
                .ok_or_else(|| invalid("cache entry has no upload timestamp"))?;
            if !self.nars.contains_key(&entry.nar_digest) {
                return Err(invalid("cache entry has no managed NAR artifact"));
            }
            if DateTime::parse_from_rfc3339(timestamp)
                .map_err(|_| invalid("invalid upload timestamp"))?
                < cutoff
            {
                expired.insert(hash.clone());
            }
        }
        // 不发布带私有悬空引用的索引；外部官方缓存提供的引用允许不在私有索引中。
        for (hash, entry) in entries {
            if !expired.contains(hash)
                && entry
                    .narinfo_meta
                    .reference_hashes()?
                    .iter()
                    .any(|dep| expired.contains(dep))
            {
                return Err(invalid(
                    "retention would remove a dependency of a retained entry; republish its closure",
                ));
            }
        }
        Ok(expired)
    }
}

fn invalid(details: &str) -> CoreError {
    CoreError::InvalidIndex {
        details: details.into(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, to_value};

    use super::*;
    use crate::{NarInfoMeta, SystemArch};

    fn hash(id: u8) -> StoreHash {
        StoreHash::parse(&format!("{id:032}")).unwrap()
    }
    fn entry(id: u8, refs: &[u8]) -> (StoreHash, IndexEntry) {
        (
            hash(id),
            IndexEntry {
                name: format!("pkg-{id}"),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta {
                    store_path: format!("/nix/store/{}-pkg-{id}", hash(id)),
                    nar_basename: format!("pkg-{id}.nar"),
                    nar_hash: format!("sha256:{id:064x}"),
                    references: refs
                        .iter()
                        .map(|value| format!("/nix/store/{}-pkg-{value}", hash(*value)))
                        .collect(),
                    ..Default::default()
                },
                nar_digest: NarDigest::new_sha256(&format!("{id:064x}")).unwrap(),
                nar_size: 100,
                added: "2020-01-01T00:00:00Z".into(),
                origin: None,
            },
        )
    }
    fn time(day: u32) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("2026-12-{day:02}T00:00:00Z"))
            .unwrap()
            .to_utc()
    }
    fn ledger(entries: &[(StoreHash, IndexEntry)]) -> UploadLedger {
        let mut ledger = UploadLedger::new("test/cache".into(), "ghcr.io".into(), time(1));
        for (hash, entry) in entries {
            ledger.uploads.insert(hash.clone(), time(1).to_rfc3339());
            ledger.nars.insert(
                entry.nar_digest.clone(),
                NarArtifact {
                    manifest_digest: entry.nar_digest.to_string(),
                    compressed_size: 50,
                },
            );
        }
        ledger
    }
    #[test]
    fn reusing_a_root_refreshes_private_dependencies_without_changing_content() {
        let entries = vec![entry(1, &[2]), entry(2, &[]), entry(3, &[])];
        let before = entries.clone();
        let mut ledger = ledger(&entries);
        ledger
            .refresh_closure(&entries, &HashSet::from([hash(1)]), time(9))
            .unwrap();
        assert_eq!(
            ledger.expired_hashes(&entries, 7, time(9)).unwrap(),
            HashSet::from([hash(3)])
        );
        assert_eq!(entries, before);
    }
    #[test]
    fn exact_seven_day_boundary_is_retained_and_old_refresh_cannot_roll_back_time() {
        let entries = vec![entry(1, &[])];
        let mut ledger = ledger(&entries);
        assert!(
            ledger
                .expired_hashes(&entries, 7, time(8))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            ledger.expired_hashes(&entries, 7, time(9)).unwrap(),
            HashSet::from([hash(1)])
        );
        ledger
            .refresh_closure(&entries, &HashSet::from([hash(1)]), time(9))
            .unwrap();
        ledger
            .refresh_closure(&entries, &HashSet::from([hash(1)]), time(2))
            .unwrap();
        assert_eq!(ledger.uploads[&hash(1)], time(9).to_rfc3339());
        assert!(ledger.expired_hashes(&entries, 0, time(9)).is_err());
    }
    #[test]
    fn corrupted_or_incomplete_ledger_cannot_authorize_collection() {
        let entries = vec![entry(1, &[2]), entry(2, &[])];
        let mut ledger = ledger(&entries);
        ledger.uploads.insert(hash(1), time(9).to_rfc3339());
        assert!(ledger.expired_hashes(&entries, 7, time(9)).is_err());
        ledger.uploads.remove(&hash(2));
        assert!(ledger.expired_hashes(&entries, 7, time(9)).is_err());
        assert!(
            ledger
                .refresh_closure(&entries, &HashSet::from([hash(3)]), time(9))
                .is_err()
        );
    }
    #[test]
    fn old_ledgers_remain_readable_and_pending_paths_survive_roundtrip() {
        let entries = vec![entry(1, &[])];
        let original = ledger(&entries);
        let mut raw = to_value(&original).unwrap();
        raw.as_object_mut().unwrap().remove("retired_paths");
        let restored: UploadLedger = from_value(raw).unwrap();
        assert_eq!(restored, original);
        let mut pending = original;
        pending.retired_paths.insert(
            entries[0].1.nar_digest.clone(),
            BTreeSet::from([entries[0].1.narinfo_meta.store_path.clone()]),
        );
        pending.validate().unwrap();
        assert_eq!(
            from_value::<UploadLedger>(to_value(&pending).unwrap()).unwrap(),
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
                entries[0].1.nar_digest.clone(),
                BTreeSet::from([path.into()]),
            );
            assert!(pending.validate().is_err());
        }
        pending.retired_paths.insert(
            entries[0].1.nar_digest.clone(),
            BTreeSet::from([entries[0].1.narinfo_meta.store_path.clone()]),
        );
        pending.nars.clear();
        assert!(pending.validate().is_err());
    }
}
