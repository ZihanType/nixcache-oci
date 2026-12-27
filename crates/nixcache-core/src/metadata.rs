//! 受信工作流用 OIDC 的自定义受众绑定本次用途和已核实的构建输入。
use std::{
    collections::{BTreeMap, BTreeSet},
    slice,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    IndexEntry, NarDigest, StoreHash,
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

/// 身份是当前作业，round 是首次冻结时的实际构建尝试。重试只发送摘要和原续期时刻。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRequest {
    pub identity: BuildIdentity,
    pub round: u64,
    pub digest: String,
    pub renewed_at: i64,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl BuildIdentity {
    pub fn input_hash(input: &[u8]) -> String {
        hex(&Sha256::digest(input))
    }

    pub fn audience(&self, origin: &str, purpose: &str) -> String {
        audience(
            purpose,
            &[
                origin,
                &self.repo,
                &self.run_id,
                &self.run_attempt,
                &self.input_hash,
                self.source_ref.as_deref().unwrap_or_default(),
            ],
        )
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MaintenanceIdentity {
    pub repo: String,
    pub run_id: String,
    pub run_attempt: String,
}

impl MaintenanceIdentity {
    pub fn audience(&self, origin: &str, purpose: &str) -> String {
        audience(
            purpose,
            &[origin, &self.repo, &self.run_id, &self.run_attempt],
        )
    }
}

fn audience(purpose: &str, fields: &[&str]) -> String {
    let mut hash = Sha256::new();
    // 对字段逐一编码长度，避免分支名等可变输入混淆字段边界。
    for field in fields {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field);
    }
    format!("nixcache:{purpose}:{}", hex(&hash.finalize()))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[serde(untagged)]
pub enum Reader {
    Actions(BuildIdentity),
    Device { repo: String },
}

/// 256 位随机数的无填充 base64url 正文固定为 43 字符。防止误将 PAT 发给 Worker。
pub fn device_verifier(token: &str) -> Option<String> {
    let body = token.strip_prefix("nco1_")?;
    (body.len() == 43
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then(|| hex(&Sha256::digest(token.as_bytes())))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexRequest {
    pub identity: Reader,
    pub after: Option<StoreHash>,
    pub limit: Option<u16>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexPage {
    pub cursor: Option<u64>,
    pub public_key: Option<String>,
    pub entries: Vec<IndexEntry>,
    pub next: Option<StoreHash>,
}

pub struct ProductionIndex {
    pub cursor: u64,
    pub public_key: Option<String>,
    pub entries: Vec<IndexEntry>,
}

/// 只有已核实归档的受信作业可以提交，Worker 另行核对固定公钥。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublishRequest {
    pub identity: BuildIdentity,
    pub entry: IndexEntry,
    pub manifest_digest: NarDigest,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Published {
    pub entry: IndexEntry,
    pub manifest_digest: NarDigest,
    pub retained_at: i64,
    pub retain_until: i64,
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
    let message = fingerprint(
        &meta.store_path,
        &meta.nar_hash,
        entry.nar_size,
        &meta.references,
    )?;
    verify_signature(key, &message, &meta.signatures)?;
    Some((hash, message))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LookupRequest {
    pub identity: Reader,
    pub store_hash: StoreHash,
}

/// 受信作业在签名前核对目标和已存在的内容，不接受来自构建钩子的网络调用。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareRequest {
    pub identity: BuildIdentity,
    pub store_hash: StoreHash,
    pub fingerprint: String,
    pub public_key: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConflictDiagnostic {
    pub accepted: String,
    pub submitted: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesRequest {
    pub identity: Reader,
    pub after: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub version: u64,
    pub store_hash: StoreHash,
    pub entry: Option<IndexEntry>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesPage {
    pub public_key: String,
    pub changes: Vec<Change>,
    pub more: bool,
}

/// 官方签名覆盖的完整材料。两端都从固定公钥验签，验收可在离线环境复验。
#[derive(Deserialize, Serialize)]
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialRequest {
    pub identity: BuildIdentity,
    pub fingerprint: String,
    pub evidence: OfficialEvidence,
}

/// 仅受信的发布请求返回待发布状态和官方证据。读取接口只返回已发布的私有条目。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationState {
    pub published: Option<Published>,
    pub official: Option<OfficialEvidence>,
    pub pending: bool,
}

// 每项至多六条 SQL。四项加轮次核对最多 26 条，余量留给其他认证检查及大引用集合。
pub const BATCH_LIMIT: usize = 4;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationBatch {
    pub identity: BuildIdentity,
    pub items: Vec<BatchItem>,
}

/// 只合并请求，不改变预检、签名核验及单项事务的边界。
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BatchItem {
    Prepare {
        store_hash: StoreHash,
        fingerprint: String,
        public_key: String,
    },
    Private {
        entry: Box<IndexEntry>,
        manifest_digest: NarDigest,
    },
    Official {
        evidence: OfficialEvidence,
        fingerprint: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchError {
    Conflict,
    Denied,
    Unavailable,
}

pub type BatchResult = Result<PublicationState, BatchError>;

/// 本轮直接取受信发布操作。重跑时额外携带已复核的原尝试与私有路径。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenewRequest {
    pub identity: BuildIdentity,
    pub carried: BTreeMap<u64, BTreeSet<StoreHash>>,
}
