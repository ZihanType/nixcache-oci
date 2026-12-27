use serde::{Deserialize, Serialize};
use time::{SignedDuration, UtcDateTime};

use crate::CoreError;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NarArtifact {
    pub manifest_digest: String,
    pub compressed_size: u64,
}

/// 清理索引与回收孤立 NAR 共用相同的保留期限和溢出校验。
pub fn retention_cutoff(now: UtcDateTime, days: u64) -> Result<UtcDateTime, CoreError> {
    if days == 0 {
        return Err(invalid("retention days must be positive"));
    }
    let days = i32::try_from(days).map_err(|_| invalid("retention days overflow"))?;
    now.checked_sub(SignedDuration::DAY * days)
        .ok_or_else(|| invalid("retention cutoff overflow"))
}

fn invalid(details: &str) -> CoreError {
    CoreError::InvalidIndex {
        details: details.into(),
    }
}
