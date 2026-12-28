//! 受信工作流用 OIDC 的自定义受众绑定本次用途和已核实的构建输入。
use std::{
    collections::{BTreeMap, BTreeSet},
    slice,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use strum::{EnumString, IntoStaticStr};

use crate::{
    IndexEntry, NarDigest, StoreHash,
    signature::{OFFICIAL_KEY, fingerprint, verify_signature},
    validate_store_path,
};

/// 每次 Worker 请求的 D1 实测成本。只有全部 SQL 均返回读写计量时才能发送该头。
pub const D1_HEADER: &str = "x-nixcache-d1";

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub struct D1Cost {
    pub queries: u64,
    pub read: u64,
    pub written: u64,
}

/// 原生客户端与 Worker 共用的 HTTP 协议。恢复会话只接受独立凭据。
#[derive(Clone, Copy, EnumString, IntoStaticStr, PartialEq)]
pub enum Route {
    #[strum(serialize = "/v1/backup")]
    Backup,
    #[strum(serialize = "/v1/inventory")]
    Inventory,
    #[strum(serialize = "/v1/freeze")]
    Freeze,
    #[strum(serialize = "/v1/verify")]
    Verify,
    #[strum(serialize = "/v1/index")]
    Index,
    #[strum(serialize = "/v1/changes")]
    Changes,
    #[strum(serialize = "/v1/lookup")]
    Lookup,
    #[strum(serialize = "/v1/proofs")]
    Proofs,
    #[strum(serialize = "/v1/publish-status")]
    Status,
    #[strum(serialize = "/v1/publish-close")]
    Close,
    #[strum(serialize = "/v1/publish-cancel")]
    Cancel,
    #[strum(serialize = "/v1/gc")]
    Gc,
    #[strum(serialize = "/v1/publish")]
    Publish,
    #[strum(serialize = "/v1/prepare")]
    Prepare,
    #[strum(serialize = "/v1/official")]
    Official,
    #[strum(serialize = "/v1/repair")]
    Repair,
    #[strum(serialize = "/v1/repair-recovered")]
    RepairRecovered,
    #[strum(serialize = "/v1/retries")]
    Retries,
    #[strum(serialize = "/v1/recover")]
    Recover,
    #[strum(serialize = "/v1/batch")]
    Batch,
    #[strum(serialize = "/v1/reuse")]
    Reuse,
    #[strum(serialize = "/v1/registered")]
    Registered,
    #[strum(serialize = "/v1/renew")]
    Renew,
}

impl Route {
    pub fn body_limit(self) -> usize {
        // 身份只含仓库、轮次、分支与输入摘要。每个引用集合与归档批次预留 256 KiB。
        const ENTRY: usize = 256 * 1024;
        match self {
            Self::Backup
            | Self::Retries
            | Self::Inventory
            | Self::Freeze
            | Self::Verify
            | Self::Index
            | Self::Changes
            | Self::Lookup
            | Self::Status
            | Self::Close
            | Self::Cancel => 4096,
            // 身份沿用读取请求的 4 KiB，每个哈希另计 32 字符、引号与分隔符。
            Self::Proofs => 4096 + PROOF_LIMIT * 35,
            Self::RepairRecovered
            | Self::Repair
            | Self::Gc
            | Self::Publish
            | Self::Prepare
            | Self::Official => ENTRY,
            Self::Batch | Self::Recover => BATCH_LIMIT * ENTRY,
            Self::Reuse => REUSE_LIMIT * ENTRY,
            // D1 绑定单个值最大 2 MiB。只传上轮复用路径的去重哈希。
            Self::Registered | Self::Renew => 2 * 1024 * 1024,
        }
    }

    pub fn purpose(self) -> Option<&'static str> {
        Some(match self {
            Self::Index | Self::Lookup | Self::Changes | Self::Proofs => "read",
            Self::Publish
            | Self::Prepare
            | Self::Official
            | Self::Batch
            | Self::Reuse
            | Self::Status => "publish",
            Self::Freeze => "freeze",
            Self::Verify => "verify",
            Self::Close => "close",
            Self::Cancel => "cancel",
            Self::Registered => "registered",
            Self::Renew => "renew",
            Self::Inventory => "inventory",
            Self::Gc => "gc",
            Self::Backup => "backup",
            Self::Repair | Self::Retries => "repair",
            Self::RepairRecovered => "repair-recovered",
            Self::Recover => return None,
        })
    }

    pub fn accepts_pending(self) -> bool {
        matches!(self, Self::Publish | Self::Prepare | Self::Official)
    }
}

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

/// 修复作业单独认证。原验收身份与快照只用于复核，不能用于申请写入凭据。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RepairRequest {
    pub identity: MaintenanceIdentity,
    pub report: RepairReport,
}

/// 手动复核灾备后的清单故障，禁止以历史附件、旧操作或原快照授权。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveredRequest {
    pub identity: MaintenanceIdentity,
    pub operation: RecoveredOperation,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum RecoveredOperation {
    Next { after: Option<NarDigest> },
    Check(ArchiveProof),
    Release(ArchiveProof),
    Missing(ArchiveProof),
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RepairReport {
    pub source: SnapshotRequest,
    pub frozen_at: i64,
    pub archive: Private,
    pub operation: RepairOperation,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum RepairOperation {
    Check,
    /// 原故障均已消除。仅允许独立修复身份为首次冻结的快照领取一次调度机会。
    ClaimRetry,
    /// 原冻结快照对应的正文和受控清单均已重新核实。
    Release,
    Isolate {
        blob_missing: bool,
        manifest_missing: bool,
    },
}

impl RepairRequest {
    /// 同时绑定当前运行和整个请求，检查令牌不能重用于隔离或改换归档。
    pub fn audience(origin: &str, request: &[u8]) -> String {
        audience("repair", &[origin, &BuildIdentity::input_hash(request)])
    }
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

/// 单路径和批量协议共享载荷，单路径继续使用原有的扁平 JSON。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Single<T> {
    pub identity: BuildIdentity,
    #[serde(flatten)]
    pub item: T,
}

pub type PrepareRequest = Single<Prepare>;
pub type PublishRequest = Single<Upload>;
pub type OfficialRequest = Single<Official>;

/// 只有已核实归档的受信作业可以提交，Worker 另行核对固定公钥。
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Private {
    pub entry: Box<IndexEntry>,
    pub manifest_digest: NarDigest,
}

/// 经核实的原归档与隔离版本共同构成修复依据，二者不能分开使用。
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveProof {
    pub archive: Private,
    pub version: u64,
}

/// 仅发布预检可以取得隔离依据。只有自身正文缺失的私有条目允许补传。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Isolation {
    pub fingerprint: String,
    pub archive: Option<Private>,
    pub version: Option<u64>,
}

/// 发布时带回预检时的故障版本，防止普通上传或过期补传解除后来发生的隔离。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Restore {
    pub original: NarDigest,
    pub version: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    pub entry: Box<IndexEntry>,
    pub manifest_digest: NarDigest,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore: Option<Restore>,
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
    let message = entry.fingerprint()?;
    verify_signature(key, &message, &meta.signatures)?;
    Some((hash, message))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LookupRequest {
    pub identity: Reader,
    pub store_hash: StoreHash,
}

/// 沿用索引分页上限，控制单次读取和返回的官方证明总量。
pub const PROOF_LIMIT: usize = 64;

/// 仅供受信构建查询可用的官方证明，客户端按完整路径和内容逐条验签。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProofRequest {
    pub identity: BuildIdentity,
    pub hashes: Vec<StoreHash>,
}

/// 受信作业在签名前核对目标和已存在的内容，不接受来自构建钩子的网络调用。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Prepare {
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Official {
    pub fingerprint: String,
    pub evidence: OfficialEvidence,
}

/// 仅受信的发布请求返回待发布状态。设备读取接口只返回已发布的私有条目。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationState {
    pub published: Option<Published>,
    pub official: Option<OfficialEvidence>,
    pub pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<Isolation>,
}

// 每项至多六条 SQL。四项加轮次核对最多 26 条，余量留给其他认证检查及大引用集合。
pub const BATCH_LIMIT: usize = 4;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationBatch {
    pub identity: BuildIdentity,
    pub items: Vec<BatchItem>,
}

// 按 Worker README 的暖轮测量限制单批验签和返回的元数据量。
pub const REUSE_LIMIT: usize = 6;

/// 批次身份覆盖本次核对的有序内容。原样重试复用同一身份，后续补漏另行核对当前状态。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReuseBatch {
    pub identity: BuildIdentity,
    pub batch_id: String,
    pub items: Vec<Prepare>,
}

/// 新产物独立提交，运行依赖不齐时可留待本轮其他机器补齐。
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BatchItem {
    Private(Upload),
    Official(Official),
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchError {
    Recheck,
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
