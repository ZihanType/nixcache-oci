//! 构建回执、验收重试和私有或官方签名的核实依据。
use crate::error::core_error;
use crate::error::entry_error;
use error2::prelude::*;
use std::{fmt::Display, num::NonZeroU64, ops::Deref, slice, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

use crate::{
    BuildRound, Compression, CoreError, ExpiresAt, FrozenAt, IndexEntry, InputHash, NixHash,
    NixSignature, PublicKey, Repository, RunAttempt, RunId, StoreBasename, StoreHash, StorePath,
    retention::RetryOrigin,
    signature::{OFFICIAL_KEY, fingerprint, verify_signature},
    types::valid_text,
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

#[must_use]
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
        if fields
            .source_ref
            .as_deref()
            .is_some_and(|value| !valid_text(value))
        {
            return Err(entry_error::SourceRef2
                .build()
                .context(core_error::InvalidEntry2));
        }
        Ok(Self(fields))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildIdentityFields {
    pub repo: Repository,
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub run_id: RunId,
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub run_attempt: RunAttempt,
    pub input_hash: InputHash,
    pub source_ref: Option<String>,
}

/// 原运行、提供故障依据的验收尝试和首次冻结的构建轮次可各不相同。
#[must_use]
#[derive(Deserialize, Serialize)]
#[serde(try_from = "RetryMessage", into = "RetryMessage")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRetry(pub(crate) RetryOrigin);

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetryMessage {
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    run: RunId,
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    attempt: RunAttempt,
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    round: BuildRound,
    frozen_at: FrozenAt,
    expires_at: ExpiresAt,
}

impl SnapshotRetry {
    pub fn run(&self) -> RunId {
        self.0.run()
    }
    pub fn round(&self) -> BuildRound {
        self.0.round()
    }
    pub fn attempt(&self) -> RunAttempt {
        self.0.attempt()
    }
    pub fn active(&self, now: time::UtcDateTime) -> bool {
        self.0.frozen_at().utc() <= now && now < self.0.expires_at().utc()
    }
}

impl TryFrom<RetryMessage> for SnapshotRetry {
    type Error = CoreError;
    fn try_from(input: RetryMessage) -> Result<Self, CoreError> {
        RetryOrigin::try_new(
            input.run,
            input.round,
            input.attempt,
            input.frozen_at,
            input.expires_at,
        )
        .attach()
        .map(Self)
    }
}
impl From<SnapshotRetry> for RetryMessage {
    fn from(snapshot: SnapshotRetry) -> Self {
        let origin = snapshot.0;
        Self {
            run: origin.run(),
            round: origin.round(),
            attempt: origin.attempt(),
            frozen_at: origin.frozen_at(),
            expires_at: origin.expires_at(),
        }
    }
}

impl BuildIdentity {
    pub fn input_hash(input: &[u8]) -> InputHash {
        InputHash::from_bytes(input)
    }
}

/// 已绑定私有归档名、摘要和压缩大小，签名仍需用调用方的密钥核实。
#[must_use]
pub struct PrivateArchive<'a> {
    entry: &'a IndexEntry,
    size: NonZeroU64,
    fingerprint: String,
}

impl<'a> PrivateArchive<'a> {
    /// `None` 表示条目不满足私有归档的压缩约束。
    pub fn from_entry(entry: &'a IndexEntry) -> Option<Self> {
        let meta = &entry.narinfo_meta;
        let hash = meta.store_path.hash();
        if !meta.nar_basename.is_private_for(hash)
            || meta.compression != Some(Compression::Zstd)
            || meta.file_hash.as_deref() != Some(entry.nar_digest.as_str())
        {
            return None;
        }
        Some(Self {
            entry,
            size: meta.file_size?,
            fingerprint: entry.fingerprint(),
        })
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// `None` 表示没有匹配当前信任根的 Nix 签名。
    pub fn verify(self, key: &PublicKey) -> Option<SignedEntry<'a>> {
        verify_signature(key, &self.fingerprint, &self.entry.narinfo_meta.signatures)?;
        Some(SignedEntry(self))
    }
}

/// 签名只覆盖路径、未压缩 NAR 和引用。清单绑定与远端可见性必须另行核实。
#[must_use]
pub struct SignedEntry<'a>(PrivateArchive<'a>);

impl<'a> SignedEntry<'a> {
    pub fn entry(&self) -> &'a IndexEntry {
        self.0.entry
    }

    pub fn hash(&self) -> &'a StoreHash {
        self.entry().narinfo_meta.store_path.hash()
    }

    pub fn size(&self) -> NonZeroU64 {
        self.0.size
    }

    pub fn fingerprint(&self) -> &str {
        self.0.fingerprint()
    }
}

/// `None` 表示压缩绑定或签名未通过核实，调用方不得将条目作为已验证内容使用。
pub fn verified_content<'a>(entry: &'a IndexEntry, key: &PublicKey) -> Option<SignedEntry<'a>> {
    PrivateArchive::from_entry(entry)?.verify(key)
}

/// 官方签名覆盖的完整材料。结构检查先核对固定签名者，实际操作仍需独立验签。
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "OfficialEvidenceFields")]
pub struct OfficialEvidence(Box<OfficialEvidenceFields>);

impl Deref for OfficialEvidence {
    type Target = OfficialEvidenceFields;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryFrom<OfficialEvidenceFields> for OfficialEvidence {
    type Error = CoreError;
    fn try_from(fields: OfficialEvidenceFields) -> Result<Self, Self::Error> {
        if fields.signature.name() != OFFICIAL_KEY.name() {
            return Err(entry_error::OfficialSigner2
                .build()
                .context(core_error::InvalidEntry2));
        }
        Ok(Self(Box::new(fields)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialEvidenceFields {
    pub store_path: StorePath,
    pub nar_hash: NixHash,
    pub nar_size: NonZeroU64,
    pub references: Vec<StoreBasename>,
    pub signature: NixSignature,
}

impl OfficialEvidence {
    /// `None` 表示未能取得有效的官方签名证明，调用方据此拒绝免传。
    pub fn verify(&self) -> Option<(StoreHash, String)> {
        let proof = fingerprint(
            &self.store_path,
            &self.nar_hash,
            self.nar_size,
            &self.references,
        );
        verify_signature(&OFFICIAL_KEY, &proof, slice::from_ref(&self.signature))?;
        Some((self.store_path.hash().clone(), proof))
    }
}
