//! 构建回执、验收重试和私有或官方签名的核实依据。
use std::slice;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    IndexEntry, StoreHash,
    signature::{OFFICIAL_KEY, fingerprint, verify_signature},
    validate_store_path,
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildIdentity {
    pub repo: String,
    pub run_id: String,
    pub run_attempt: String,
    pub input_hash: String,
    pub source_ref: Option<String>,
}

/// 原运行、提供故障依据的验收尝试和首次冻结的构建轮次可各不相同。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SnapshotRetry {
    pub run: String,
    pub attempt: String,
    pub round: String,
    pub frozen_at: i64,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl BuildIdentity {
    pub fn input_hash(input: &[u8]) -> String {
        hex(&Sha256::digest(input))
    }
}

/// 指纹只覆盖完整路径、未压缩 NAR 和引用集合。相同内容不要求相同的压缩方式。
pub fn verified_content(entry: &IndexEntry, key: &str) -> Option<(StoreHash, String)> {
    let meta = &entry.narinfo_meta;
    let hash = entry.store_hash()?;
    if meta.nar_basename != format!("{hash}.nar.zst")
        || meta.compression.as_deref() != Some("zstd")
        || meta.file_hash.as_deref() != Some(entry.nar_digest.as_str())
        || meta.file_size.unwrap_or(0) == 0
        || meta.store_path != format!("/nix/store/{hash}-{}", entry.name)
        || meta.references.iter().any(|r| r.contains('/'))
        || meta
            .ca
            .as_ref()
            .is_some_and(|ca| ca.contains(char::is_control))
        || meta.signatures.iter().any(|s| s.contains(char::is_control))
    {
        return None;
    }
    let message = entry.fingerprint()?;
    verify_signature(key, &message, &meta.signatures)?;
    Some((hash, message))
}

/// 官方签名覆盖的完整材料。使用固定公钥验签，验收可在离线环境复验。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialEvidence {
    pub store_path: String,
    pub nar_hash: String,
    pub nar_size: u64,
    pub references: Vec<String>,
    pub signature: String,
}

impl OfficialEvidence {
    pub fn verify(&self) -> Option<(StoreHash, String)> {
        if self
            .references
            .iter()
            .any(|reference| reference.contains('/'))
        {
            return None;
        }
        let hash = validate_store_path(&self.store_path).ok()?;
        let proof = fingerprint(
            &self.store_path,
            &self.nar_hash,
            self.nar_size,
            &self.references,
        )?;
        verify_signature(OFFICIAL_KEY, &proof, slice::from_ref(&self.signature))?;
        Some((hash, proof))
    }
}
