//! 只把拒收回执实际遇到的错误写入加密计划。运行时保留具体错误，回读时保留完整原因链。
use crate::{artifact::ArtifactError, workflow::Causes};
use error2::prelude::*;
use nixcache_core::{NarDigest, StoreHash, json::JsonError};
use nixcache_ghcr::OciError;
use serde::{Deserialize, Serialize};
use std::{fmt, num::NonZeroU64};
#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub(super) enum ReadError {
    #[error2(display("原回执受控清单缺失 {hash}"))]
    MissingManifest {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("受控清单读取失败 {hash}，{source}"))]
    Manifest { hash: StoreHash, source: OciError },
    #[error2(display("正文读取失败 {digest}，{source}"))]
    Body { digest: NarDigest, source: OciError },
    #[error2(display("正文缺失 {digest}"))]
    MissingBody {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    BodySize {
        source: BodyMismatch,
        backtrace: Backtrace,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(try_from = "Measurement")]
pub struct BodyMismatch {
    digest: NarDigest,
    expected: NonZeroU64,
    actual: u64,
}
impl std::fmt::Display for BodyMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            digest,
            expected,
            actual,
            ..
        } = self;
        write!(f, "正文 {digest} 预期 {expected} 字节，实际 {actual} 字节")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Measurement {
    digest: NarDigest,
    expected: NonZeroU64,
    actual: u64,
}

#[derive(Debug)]
pub(super) struct MatchingSize {
    digest: NarDigest,
    size: NonZeroU64,
}
impl std::fmt::Display for MatchingSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { digest, size, .. } = self;
        write!(
            f,
            "正文 {digest} 的长度与预期的 {size} 字节相符，不能作为拒收依据"
        )
    }
}

impl TryFrom<Measurement> for BodyMismatch {
    type Error = MatchingSize;

    fn try_from(value: Measurement) -> Result<Self, Self::Error> {
        let Measurement {
            digest,
            expected,
            actual,
        } = value;
        if expected.get() == actual {
            return Err(MatchingSize {
                digest,
                size: expected,
            });
        }
        Ok(Self {
            digest,
            expected,
            actual,
        })
    }
}

impl BodyMismatch {
    /// `None` 表示长度一致，不存在可报告的正文冲突。
    pub(super) fn observe(digest: NarDigest, expected: NonZeroU64, actual: u64) -> Option<Self> {
        #[expect(
            clippy::disallowed_methods,
            reason = "唯一的错误 MatchingSize 表示长度相同，此时没有拒收依据"
        )]
        let mismatch = Self::try_from(Measurement {
            digest,
            expected,
            actual,
        })
        .ok();
        mismatch
    }
}

#[derive(Debug)]
pub struct ReadErrors {
    first: ReadError,
    rest: Vec<ReadError>,
}

impl ReadErrors {
    /// `None` 表示本轮没有读取失败，只有非空的失败列表才需要保留。
    pub(super) fn collect(mut failures: impl Iterator<Item = ReadError>) -> Option<Self> {
        Some(Self {
            first: failures.next()?,
            rest: failures.collect(),
        })
    }
}

impl fmt::Display for ReadErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.first)?;
        for error in &self.rest {
            write!(f, "\n{error}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum ReceiptFailure {
    #[error2(display("读取回执附件失败，{source}"))]
    Artifact { source: ArtifactError },
    #[error2(display("解析回执失败，{source}"))]
    Decode { source: JsonError },
    #[error2(display("回执来源、范围或平台不符"))]
    Identity { backtrace: Backtrace },
    #[error2(display("回执已过期"))]
    Expired { backtrace: Backtrace },
    #[error2(display("核对受控清单失败 {hash}，{source}"))]
    Verify {
        hash: StoreHash,
        source: Box<OciError>,
    },
    #[error2(display("受控清单不符 {hash}"))]
    Manifest {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("缺少压缩大小 {digest}"))]
    MissingSize {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("共享归档大小冲突 {digest}"))]
    SharedSize {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    ReadChecks {
        source: Box<ReadErrors>,
        backtrace: Backtrace,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Rejection {
    Isolated {},
    Receipt { reason: RejectionReason },
}

/// 读写拒收材料时只依赖业务分类、结构化证据及本次运行留下的诊断。
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RejectionReason {
    category: Category,
    causes: Causes,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum Category {
    Artifact,
    Decode,
    Identity,
    Expired,
    Verify(StoreHash),
    Manifest(StoreHash),
    MissingSize(NarDigest),
    SharedSize(NarDigest),
    ReadChecks {
        first: ReadReport,
        rest: Vec<ReadReport>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadReport {
    evidence: ReadEvidence,
    causes: Causes,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum ReadEvidence {
    MissingManifest(StoreHash),
    Manifest(StoreHash),
    Body(NarDigest),
    MissingBody(NarDigest),
    BodySize(BodyMismatch),
}

impl From<ReadError> for ReadReport {
    fn from(error: ReadError) -> Self {
        let causes = Causes::capture(&error);
        let evidence = match error {
            ReadError::MissingManifest { hash, .. } => ReadEvidence::MissingManifest(hash),
            ReadError::Manifest { hash, .. } => ReadEvidence::Manifest(hash),
            ReadError::Body { digest, .. } => ReadEvidence::Body(digest),
            ReadError::MissingBody { digest, .. } => ReadEvidence::MissingBody(digest),
            ReadError::BodySize { source, .. } => ReadEvidence::BodySize(source),
        };
        Self { causes, evidence }
    }
}

impl From<ReceiptFailure> for RejectionReason {
    fn from(error: ReceiptFailure) -> Self {
        let causes = Causes::capture(&error);
        let category = match error {
            ReceiptFailure::Artifact { .. } => Category::Artifact,
            ReceiptFailure::Decode { .. } => Category::Decode,
            ReceiptFailure::Identity { .. } => Category::Identity,
            ReceiptFailure::Expired { .. } => Category::Expired,
            ReceiptFailure::Verify { hash, .. } => Category::Verify(hash),
            ReceiptFailure::Manifest { hash, .. } => Category::Manifest(hash),
            ReceiptFailure::MissingSize { digest, .. } => Category::MissingSize(digest),
            ReceiptFailure::SharedSize { digest, .. } => Category::SharedSize(digest),
            ReceiptFailure::ReadChecks { source, .. } => Category::ReadChecks {
                first: source.first.into(),
                rest: source.rest.into_iter().map(ReadReport::from).collect(),
            },
        };
        Self { category, causes }
    }
}

impl fmt::Debug for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Isolated {} => f.write_str("仍处于隔离状态"),
            Self::Receipt { reason } => write!(f, "{reason:?}"),
        }
    }
}

impl std::error::Error for ReadErrors {}

impl std::error::Error for BodyMismatch {}
