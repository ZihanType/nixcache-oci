//! 构建回执、验收重试和私有或官方签名的核实依据。
use std::{fmt::Display, ops::Deref, slice, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use sha2::{Digest, Sha256};

use crate::{
    CoreError, EntryError, FrozenAt, IndexEntry, RunAttempt, RunId, StoreHash,
    signature::{OFFICIAL_KEY, fingerprint, verify_signature},
    types::{valid_repository, valid_text, validate_nix_hash, validate_store_path_basename},
    validate_store_path,
};

// 工作流计划与重试消息用十进制文本传递编号，避免 JavaScript 丢失精度。
fn encode<S: Serializer>(value: &impl Display, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

fn decode<'de, D: Deserializer<'de>, T: FromStr>(deserializer: D) -> Result<T, D::Error>
where
    T::Err: Display,
{
    String::deserialize(deserializer)?
        .parse()
        .map_err(Error::custom)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "BuildIdentityFields")]
pub struct BuildIdentity(BuildIdentityFields);

impl Deref for BuildIdentity {
    type Target = BuildIdentityFields;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<BuildIdentityFields> for BuildIdentity {
    type Error = CoreError;
    fn try_from(fields: BuildIdentityFields) -> Result<Self, Self::Error> {
        let invalid = |field| CoreError::InvalidEntry {
            details: EntryError::Identity(field),
        };
        if !valid_repository(&fields.repo) {
            return Err(invalid("repo"));
        }
        // 输入身份由 SHA-256 的小写十六进制文本表示。
        if fields.input_hash.len() != 64
            || !fields
                .input_hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(invalid("input_hash"));
        }
        if fields
            .source_ref
            .as_deref()
            .is_some_and(|value| !valid_text(value))
        {
            return Err(invalid("source_ref"));
        }
        Ok(Self(fields))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildIdentityFields {
    pub repo: String,
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub run_id: RunId,
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub run_attempt: RunAttempt,
    pub input_hash: String,
    pub source_ref: Option<String>,
}

/// 原运行、提供故障依据的验收尝试和首次冻结的构建轮次可各不相同。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SnapshotRetry {
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub run: RunId,
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub attempt: RunAttempt,
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub round: RunAttempt,
    pub frozen_at: FrozenAt,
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
#[serde(try_from = "OfficialEvidenceFields")]
pub struct OfficialEvidence(OfficialEvidenceFields);

impl Deref for OfficialEvidence {
    type Target = OfficialEvidenceFields;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<OfficialEvidenceFields> for OfficialEvidence {
    type Error = CoreError;
    fn try_from(fields: OfficialEvidenceFields) -> Result<Self, Self::Error> {
        validate_store_path(&fields.store_path)?;
        validate_nix_hash(&fields.nar_hash)?;
        if fields.nar_size == 0 {
            return Err(CoreError::InvalidEntry {
                details: EntryError::Size("NarSize"),
            });
        }
        for reference in &fields.references {
            validate_store_path_basename(reference)?;
        }
        if !valid_text(&fields.signature) {
            return Err(CoreError::InvalidEntry {
                details: EntryError::Text("Sig"),
            });
        }
        Ok(Self(fields))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialEvidenceFields {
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
