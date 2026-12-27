//! 回收仅由独立维护工作流调用，不登记构建轮次或接收私有输入。
use serde::{Deserialize, Serialize};

use crate::{NarDigest, StoreHash, metadata::MaintenanceIdentity};

/// 保留期与 0002 中的上传时间账本一致，按 UTC 整秒比较。
pub const RETENTION_DAYS: u64 = 3;

/// 只读盘点独立授权，不接收任何回收操作。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryRequest {
    pub identity: MaintenanceIdentity,
    pub after: Option<NarDigest>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcRequest {
    pub identity: MaintenanceIdentity,
    pub operation: GcOperation,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum GcOperation {
    Inventory {
        at: i64,
        after: Option<NarDigest>,
    },
    Commit {
        at: i64,
    },
    QueueOrphans(Vec<Version>),
    Confirm(Vec<Version>),
    Record(Vec<Version>),
    Expired {
        at: Option<i64>,
        after: Option<StoreHash>,
    },
}

/// 操作明细清理是 GC 提交事务的一部分，单独报告该语句连同触发器的实际计量。
#[derive(Serialize, Deserialize)]
pub struct CleanupCost {
    pub read: u64,
    pub written: u64,
}

#[derive(Serialize, Deserialize)]
pub struct GcCommit {
    pub removed: usize,
    pub cleanup: Option<CleanupCost>,
}

#[derive(Serialize, Deserialize)]
pub struct ExpiredPage {
    pub at: i64,
    pub paths: Vec<ExpiredPath>,
}

#[derive(Serialize, Deserialize)]
pub struct ExpiredPath {
    pub store_hash: StoreHash,
    pub path: String,
    pub digest: NarDigest,
}

#[derive(Serialize, Deserialize)]
pub struct Archive {
    pub digest: NarDigest,
    pub compressed_size: u64,
    pub manifest_digest: NarDigest,
    pub ref_count: usize,
    pub waiting: u8,
    pub retired: Option<String>,
}

/// 一个版本约 200 字节，单批 256 个留足 JSON 和 Worker 内存余量。
pub const VERSION_BATCH: usize = 256;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Version {
    pub digest: NarDigest,
    pub manifest_digest: NarDigest,
    pub compressed_size: u64,
}
