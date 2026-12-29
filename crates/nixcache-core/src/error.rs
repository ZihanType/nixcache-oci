use std::{fmt, num::ParseIntError};

use thiserror::Error;

use crate::{NarDigest, OriginMetadata, StoreHash};

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum TypeError {
    #[error("StoreHash length mismatch: expected 32 base32 chars, found {actual}")]
    StoreHashInvalidLength { actual: usize },

    #[error("Invalid Nix base32 character '{char}' at index {index}")]
    StoreHashInvalidChar { char: char, index: usize },

    #[error("NarDigest missing 'sha256:' prefix in '{raw}'")]
    NarDigestMissingPrefix { raw: String },

    #[error("Unsupported NarDigest algorithm '{algorithm}'; only sha256 is accepted")]
    NarDigestInvalidAlgorithm { algorithm: String },

    #[error("NarDigest hex decode failed: expected 64 hex characters, found {actual}")]
    NarDigestInvalidHexLength { actual: usize },

    #[error("Invalid hex character '{char}' in digest at index {index}")]
    NarDigestInvalidHexChar { char: char, index: usize },

    #[error("Unsupported Nix hash algorithm '{algorithm}'; only sha256 is accepted")]
    NixHashInvalidAlgorithm { algorithm: String },

    #[error("Nix hash length mismatch: expected {expected}, found {actual}")]
    NixHashInvalidLength {
        expected: &'static str,
        actual: usize,
    },

    #[error("Invalid Nix hash character '{char}' at index {index}")]
    NixHashInvalidChar { char: char, index: usize },

    #[error("Invalid StorePath format: '{raw}'")]
    InvalidStorePathFormat { raw: String },

    #[error("Invalid NAR basename: '{raw}'")]
    InvalidNarBasename { raw: String },

    #[error("Unsupported system architecture identifier: '{raw}'")]
    UnknownSystemArch { raw: String },

    #[error("运行编号必须为正整数")]
    ZeroRunId,

    #[error("尝试编号必须为正整数")]
    ZeroRunAttempt,

    #[error("运行编号无效")]
    InvalidRunId(#[source] ParseIntError),

    #[error("尝试编号无效")]
    InvalidRunAttempt(#[source] ParseIntError),

    #[error("作业标识为空、含首尾空白或控制字符")]
    InvalidJobId,

    #[error("Runner 标识为空、含首尾空白或控制字符")]
    InvalidRunnerId,
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum NarInfoParseError {
    #[error("Missing mandatory narinfo field: '{0}'")]
    MissingRequiredField(&'static str),

    #[error("Failed to parse integer field '{field}': {source}")]
    InvalidNumber {
        field: &'static str,
        #[source]
        source: ParseIntError,
    },

    #[error("Invalid store path format in StorePath field: '{0}'")]
    InvalidStorePath(String),

    #[error("Invalid URL or NAR basename: '{0}'")]
    InvalidUrl(String),

    #[error("Invalid reference: '{0}'")]
    InvalidReference(String),

    #[error("Deriver 无效：{0}")]
    InvalidDeriver(String),

    #[error("narinfo 元数据无效：{0}")]
    InvalidMetadata(#[source] EntryError),

    #[error("Field '{0}' must not be empty")]
    EmptyField(&'static str),

    #[error("Field '{0}' may only occur once")]
    DuplicateField(&'static str),

    #[error("Invalid hash in field '{field}': {source}")]
    InvalidHash {
        field: &'static str,
        #[source]
        source: TypeError,
    },

    #[error("Field '{0}' must be greater than zero")]
    NonPositiveSize(&'static str),

    #[error("Malformed narinfo line: '{0}'")]
    MalformedLine(String),

    #[error("NarInfo content is empty or contains no valid key-value pairs")]
    EmptyContent,
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    #[error(transparent)]
    Validation(#[from] ValidationErrors),

    #[error(transparent)]
    Type(#[from] TypeError),

    #[error(transparent)]
    NarInfoParse(#[from] NarInfoParseError),

    #[error("Invalid Schema v10 root index: {details}")]
    InvalidIndex {
        #[source]
        details: IndexError,
    },

    #[error("Invalid Schema v10 shard payload: {details}")]
    InvalidShard {
        #[source]
        details: ShardError,
    },

    #[error("Invalid Schema v10 index entry or metadata: {details}")]
    InvalidEntry {
        #[source]
        details: EntryError,
    },

    #[error("Invalid Schema v10 Merkle structure: {details}")]
    InvalidMerkle {
        #[source]
        details: ShardError,
    },

    #[error("Invalid Schema v10 shard descriptor set: {details}")]
    InvalidShardSet {
        #[source]
        details: ShardError,
    },

    #[error("Invalid canonical digest in {field}: {source}")]
    InvalidCanonicalDigest {
        field: &'static str,
        #[source]
        source: TypeError,
    },

    #[error("Schema v10 {target} exceeds limit {limit} (actual {actual})")]
    LimitExceeded {
        target: LimitTarget,
        limit: u64,
        actual: u64,
    },

    #[error(
        "Build receipt origin mismatch for entry {hash}: expected {expected:?}, got {actual:?}"
    )]
    ReceiptOriginMismatch {
        hash: StoreHash,
        expected: Box<OriginMetadata>,
        actual: Option<Box<OriginMetadata>>,
    },

    #[error("Invalid BuildReceipt: {details}")]
    InvalidReceipt {
        #[source]
        details: ReceiptError,
    },
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum EntryError {
    #[error("构建身份字段 {0} 无效")]
    Identity(&'static str),
    #[error("{field} 字段无效：{source}")]
    Field {
        field: &'static str,
        #[source]
        source: TypeError,
    },
    #[error("{0} 为空、包含首尾空白或控制字符")]
    Text(&'static str),
    #[error("{0} 必须大于零")]
    Size(&'static str),
    #[error("Deriver 不以 .drv 结尾：{0}")]
    Deriver(String),
    #[error("条目名称 {name} 与路径 {path} 不匹配")]
    Name { name: String, path: String },
    #[error("无来源平台时必须由受控清单重建且不能指定构建来源")]
    MissingSystem,
    #[error("条目添加时间无效：{0}")]
    Added(String),
    #[error("受控清单与当前条目不一致")]
    ManifestMismatch,
    #[error("绑定清单后不可追加签名")]
    AlreadyBound,
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum IndexError {
    #[error("索引公钥为空或包含控制字符")]
    PublicKey,
    #[error("索引版本应为 {expected}，实为 {actual}")]
    Version { expected: u32, actual: u32 },
    #[error("索引仓库或注册表格式无效")]
    Target,
    #[error("索引生成时间无效：{0}")]
    Generated(String),
    #[error("分片 {0} 超出范围")]
    ShardId(u16),
    #[error("分片 {0} 前缀无效")]
    Prefix(u16),
    #[error("空分片 {0} 含非空元数据")]
    Empty(u16),
    #[error("分片 {0} 大小为零")]
    Size(u16),
    #[error("分片 {id} 的 {field} 摘要无效：{actual}")]
    Digest {
        id: u16,
        field: &'static str,
        actual: String,
    },
    #[error("分片数应为 {expected}，实为 {actual}")]
    Count { expected: usize, actual: usize },
    #[error("分片 {id} 位于错误位置 {index}")]
    Order { id: u16, index: usize },
    #[error("索引条目数溢出")]
    EntryOverflow,
    #[error("根摘要应为 {expected}，实为 {actual}")]
    Merkle { expected: String, actual: String },
    #[error("索引仓库或注册表与请求目标不符")]
    TargetMismatch,
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum ShardError {
    #[error("分片版本应为 {expected}，实为 {actual}")]
    Version { expected: u32, actual: u32 },
    #[error("分片 {0} 超出范围")]
    Id(u16),
    #[error("分片 {0} 前缀无效")]
    Prefix(u16),
    #[error("条目 {hash} 不属于分片 {id}")]
    WrongShard { hash: StoreHash, id: u16 },
    #[error("条目 {hash} 的路径不匹配：{path}")]
    Path { hash: StoreHash, path: String },
    #[error("分片编号应为 {expected}，实为 {actual}")]
    Mismatch { expected: u16, actual: u16 },
    #[error("分片摘要应为 {expected}，实为 {actual}")]
    Merkle { expected: String, actual: String },
    #[error("分片数应为 {expected}，实为 {actual}")]
    Count { expected: usize, actual: usize },
    #[error("重复分片 {0}")]
    Duplicate(u16),
    #[error("缺少分片 {0}")]
    Missing(usize),
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum ReceiptError {
    #[error("回执版本应为 {expected}，实为 {actual}")]
    Version { expected: u32, actual: u32 },
    #[error("回执仓库格式无效")]
    Repository,
    #[error("回执时间无效：{0}")]
    Timestamp(String),
    #[error("回执公钥为空或包含控制字符")]
    PublicKey,
    #[error("上传条目 {0} 与回执平台不一致")]
    System(StoreHash),
    #[error("上传条目 {hash} 与路径 {path} 不一致")]
    Path { hash: StoreHash, path: String },
    #[error("根产物 {0} 未被捕获或重复出现")]
    Root(StoreHash),
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum LedgerError {
    #[error("保留天数必须为正整数")]
    ZeroDays,
    #[error("保留天数溢出：{0}")]
    DaysOverflow(u64),
    #[error("保留期截止时间溢出")]
    CutoffOverflow,
    #[error("上传账本头部无效")]
    Header,
    #[error("原始 Nix 指纹格式错误")]
    Fingerprint,
    #[error("缺少原始 Nix 签名")]
    Signature,
    #[error("缺失正文的指纹与隔离范围不符：{0}")]
    FingerprintMismatch(StoreHash),
    #[error("上传时间无效：{0}")]
    Timestamp(String),
    #[error("压缩归档大小为零：{0}")]
    ZeroSize(NarDigest),
    #[error("已退出索引的路径引用未知清单：{0}")]
    UnknownManifest(NarDigest),
    #[error("官方路径同时出现在私有索引中：{0}")]
    OfficialConflict(StoreHash),
    #[error("捕获的路径已不存在：{0}")]
    MissingObserved(StoreHash),
    #[error("缺少上传时间：{0}")]
    MissingTimestamp(StoreHash),
    #[error("缺少归档记录：{0}")]
    MissingArchive(StoreHash),
    #[error("验收重试冻结时间无效：{0}")]
    InvalidRetry(i64),
}

/// 批量校验至少有两处独立失败时保留每一项，单项失败仍直接返回其具体类别。
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub struct ValidationErrors(Vec<CoreError>);

impl ValidationErrors {
    pub fn errors(&self) -> &[CoreError] {
        &self.0
    }
}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, error) in self.0.iter().enumerate() {
            if index > 0 {
                writeln!(f)?;
            }
            write!(f, "{error}")?;
        }
        Ok(())
    }
}

pub(crate) fn checked(mut errors: Vec<CoreError>) -> Result<(), CoreError> {
    match errors.len() {
        0 => Ok(()),
        1 => Err(errors.remove(0)),
        _ => Err(ValidationErrors(errors).into()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitTarget {
    ShardBytes(u16),
    ShardEntries(u16),
    NarSize(String),
}

impl fmt::Display for LimitTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShardBytes(id) => write!(f, "分片 {id} 解压后字节数"),
            Self::ShardEntries(id) => write!(f, "分片 {id} 条目数"),
            Self::NarSize(path) => write!(f, "{path} 未压缩 NAR 大小"),
        }
    }
}
