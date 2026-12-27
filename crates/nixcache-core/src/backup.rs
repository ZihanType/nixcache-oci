//! 只导出能重建生产索引、引用与账本的已发布内容。排除设备、快照和所有任务。
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    NarDigest, StoreHash,
    gc::RETENTION_DAYS,
    metadata::{MaintenanceIdentity, OfficialEvidence, Published, verified_content},
    timestamp,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupRequest {
    pub identity: MaintenanceIdentity,
    pub after: Option<StoreHash>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupPage {
    pub public_key: String,
    pub entries: Vec<(StoreHash, Saved)>,
    pub total: Option<u64>,
    // 迁移前允许从旧 Worker 读取没有隔离字段的分页。
    #[serde(default)]
    pub isolated: BTreeSet<StoreHash>,
    #[serde(default)]
    pub faults: BTreeMap<NarDigest, Fault>,
}

/// 故障归档由摘要定位。随私有条目一起保存的大小和清单身份不能另行选取。
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Fault {
    pub blob_missing: bool,
    pub manifest_missing: bool,
    pub confirmed_at: i64,
    pub snapshot: Option<SnapshotSource>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotSource {
    pub run: String,
    pub attempt: String,
    pub round: String,
    pub digest: String,
    pub frozen_at: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Saved {
    Private {
        published: Box<Published>,
        run_id: String,
        run_attempt: String,
    },
    Official {
        narinfo_meta: OfficialEvidence,
    },
}

impl Saved {
    /// 只从已验签条目重建指纹和引用。时间取原始整秒，不因备份或恢复刷新。
    pub fn fingerprint(&self, hash: &StoreHash, key: &str) -> Option<String> {
        let (actual, fingerprint) = match self {
            Self::Private {
                published,
                run_id,
                run_attempt,
            } => {
                let entry = &published.entry;
                entry.validate_structure().ok()?;
                let added = timestamp::parse(&entry.added)?.unix_timestamp();
                let retention = RETENTION_DAYS as i64 * 86400;
                if added <= 0
                    || added > published.retained_at
                    || published.retained_at.checked_add(retention)? != published.retain_until
                    || entry.origin.as_ref()?.run_id?.to_string() != *run_id
                    || run_attempt.parse::<u64>().ok()? == 0
                {
                    return None;
                }
                verified_content(entry, key)?
            }
            Self::Official { narinfo_meta } => narinfo_meta.verify()?,
        };
        (actual == *hash).then_some(fingerprint)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Recovery {
    Probe {
        repo: String,
        public_key: String,
    },
    Read {
        after: Option<StoreHash>,
    },
    Reset,
    Insert(Vec<(StoreHash, Saved)>),
    /// 引用完整写入后，再按故障归档重算隔离范围。禁止从历史快照恢复写授权。
    Isolate(BTreeMap<NarDigest, Fault>),
}
