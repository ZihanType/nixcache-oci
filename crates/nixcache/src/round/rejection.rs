//! 只把拒收回执实际遇到的错误写入加密计划。运行时保留具体错误，回读时保留完整原因链。
use std::{error::Error as StdError, fmt, num::NonZeroU64};

use nixcache_core::{NarDigest, StoreHash, json::JsonError};
use nixcache_ghcr::OciError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::{artifact::ArtifactError, workflow::Causes};

/// 本地错误不可从外部文本重建。加密记录只供诊断，不能据此重放操作。
#[derive(Debug)]
pub struct Source<E>(Origin<E>);

#[derive(Debug)]
enum Origin<E> {
    Observed(Box<E>),
    Archived(Causes),
}

impl<E> From<E> for Source<E> {
    fn from(error: E) -> Self {
        Self(Origin::Observed(Box::new(error)))
    }
}

impl<E: StdError> fmt::Display for Source<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Origin::Observed(error) => Causes::capture(error.as_ref()).fmt(f),
            Origin::Archived(causes) => causes.fmt(f),
        }
    }
}

impl<E: StdError + 'static> StdError for Source<E> {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match &self.0 {
            Origin::Observed(error) => Some(error.as_ref()),
            Origin::Archived(_) => None,
        }
    }
}

impl<E: StdError> Serialize for Source<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            Origin::Observed(error) => Causes::capture(error.as_ref()).serialize(serializer),
            Origin::Archived(causes) => causes.serialize(serializer),
        }
    }
}

impl<'de, E> Deserialize<'de> for Source<E> {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        Causes::deserialize(decoder).map(|causes| Self(Origin::Archived(causes)))
    }
}

#[derive(Debug, Error, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum ReadError {
    #[error("原回执受控清单缺失 {0}")]
    MissingManifest(StoreHash),
    #[error("受控清单读取失败 {hash}，{source}")]
    Manifest {
        hash: StoreHash,
        source: Source<OciError>,
    },
    #[error("正文读取失败 {digest}，{source}")]
    Body {
        digest: NarDigest,
        source: Source<OciError>,
    },
    #[error("正文缺失 {0}")]
    MissingBody(NarDigest),
    #[error(transparent)]
    BodySize(BodyMismatch),
}

#[derive(Debug, Error, Serialize, Deserialize)]
#[error("正文 {digest} 预期 {expected} 字节，实际 {actual} 字节")]
#[serde(try_from = "Measurement")]
pub(super) struct BodyMismatch {
    digest: NarDigest,
    expected: NonZeroU64,
    actual: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Measurement {
    digest: NarDigest,
    expected: NonZeroU64,
    actual: u64,
}

#[derive(Debug, Error)]
#[error("正文 {digest} 的长度与预期的 {size} 字节相符，不能作为拒收依据")]
pub(super) struct MatchingSize {
    digest: NarDigest,
    size: NonZeroU64,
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
    pub(super) fn observe(digest: NarDigest, expected: NonZeroU64, actual: u64) -> Option<Self> {
        Self::try_from(Measurement {
            digest,
            expected,
            actual,
        })
        .ok()
    }
}

#[derive(Debug, Error, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadErrors {
    first: ReadError,
    rest: Vec<ReadError>,
}

impl ReadErrors {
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

#[derive(Debug, Error, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum ReceiptFailure {
    #[error("读取回执附件失败，{0}")]
    Artifact(#[source] Source<ArtifactError>),
    #[error("解析回执失败，{0}")]
    Decode(#[source] Source<JsonError>),
    #[error("回执来源、范围或平台不符")]
    Identity,
    #[error("回执已过期")]
    Expired,
    #[error("核对受控清单失败 {hash}，{source}")]
    Verify {
        hash: StoreHash,
        source: Source<OciError>,
    },
    #[error("受控清单不符 {0}")]
    Manifest(StoreHash),
    #[error("缺少压缩大小 {0}")]
    MissingSize(NarDigest),
    #[error("共享归档大小冲突 {0}")]
    SharedSize(NarDigest),
    #[error(transparent)]
    ReadChecks(#[from] ReadErrors),
}

impl From<ArtifactError> for ReceiptFailure {
    fn from(error: ArtifactError) -> Self {
        Self::Artifact(error.into())
    }
}

impl From<JsonError> for ReceiptFailure {
    fn from(error: JsonError) -> Self {
        Self::Decode(error.into())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Rejection {
    Isolated {},
    Receipt { reason: ReceiptFailure },
}

impl fmt::Debug for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Isolated {} => f.write_str("仍处于隔离状态"),
            Self::Receipt { reason } => write!(f, "{reason}"),
        }
    }
}
