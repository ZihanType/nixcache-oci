use error2::prelude::*;
use std::{fmt, num::ParseIntError};

use strum::{Display, EnumString};

use crate::{
    BuildRound, NarDigest, OriginMetadata, RunAttempt, ShardId, ShardMerkleHash, StoreBasename,
    StoreHash, StorePath, Timestamp,
};

#[derive(Error2, Debug, Clone, PartialEq, Eq)]
#[error2(module, vis(pub))]
pub enum TypeError {
    #[error2(display("分片摘要必须是小写十六进制"))]
    NonCanonicalDigest { backtrace: Backtrace },
    #[error2(display("Nix 散列编码无效"))]
    NixHashInvalidEncoding { backtrace: Backtrace },
    #[error2(display("Nix 公钥格式无效"))]
    InvalidPublicKey { backtrace: Backtrace },
    #[error2(display("Nix 签名格式无效"))]
    InvalidSignature { backtrace: Backtrace },
    #[error2(display("仓库名应为 owner/repo"))]
    InvalidRepository { backtrace: Backtrace },
    #[error2(display("时间无效：{value}"))]
    InvalidTimestamp { value: String, backtrace: Backtrace },
    #[error2(display("快照标识无效"))]
    InvalidSnapshotId { backtrace: Backtrace },
    #[error2(display("构建输入散列无效"))]
    InvalidInputHash { backtrace: Backtrace },
    #[error2(display("构建轮次必须为正整数"))]
    ZeroBuildRound { backtrace: Backtrace },
    #[error2(display("构建轮次无效"))]
    InvalidBuildRound {
        source: ParseIntError,
        backtrace: Backtrace,
    },
    #[error2(display("派生路径未以 .drv 结尾：{value}"))]
    InvalidDeriver { value: String, backtrace: Backtrace },
    #[error2(display("内容寻址标记无效"))]
    InvalidCa { backtrace: Backtrace },
    #[error2(display("无效的分片编号：{value}"))]
    InvalidShardId { value: u16, backtrace: Backtrace },
    #[error2(display("不支持压缩方式 {value}"))]
    InvalidCompression { value: String, backtrace: Backtrace },

    #[error2(display("StoreHash length mismatch: expected 32 base32 chars, found {actual}"))]
    StoreHashInvalidLength { actual: usize, backtrace: Backtrace },

    #[error2(display("Invalid Nix base32 character '{char}' at index {index}"))]
    StoreHashInvalidChar {
        char: char,
        index: usize,
        backtrace: Backtrace,
    },

    #[error2(display("NarDigest missing 'sha256:' prefix in '{raw}'"))]
    NarDigestMissingPrefix { raw: String, backtrace: Backtrace },

    #[error2(display("Unsupported NarDigest algorithm '{algorithm}'; only sha256 is accepted"))]
    NarDigestInvalidAlgorithm {
        algorithm: String,
        backtrace: Backtrace,
    },

    #[error2(display("NarDigest hex decode failed: expected 64 hex characters, found {actual}"))]
    NarDigestInvalidHexLength { actual: usize, backtrace: Backtrace },

    #[error2(display("Invalid hex character '{char}' in digest at index {index}"))]
    NarDigestInvalidHexChar {
        char: char,
        index: usize,
        backtrace: Backtrace,
    },

    #[error2(display("Unsupported Nix hash algorithm '{algorithm}'; only sha256 is accepted"))]
    NixHashInvalidAlgorithm {
        algorithm: String,
        backtrace: Backtrace,
    },

    #[error2(display("Nix hash length mismatch: expected {expected}, found {actual}"))]
    NixHashInvalidLength {
        expected: &'static str,
        actual: usize,
        backtrace: Backtrace,
    },

    #[error2(display("Invalid Nix hash character '{char}' at index {index}"))]
    NixHashInvalidChar {
        char: char,
        index: usize,
        backtrace: Backtrace,
    },

    #[error2(display("Invalid StorePath format: '{raw}'"))]
    InvalidStorePathFormat { raw: String, backtrace: Backtrace },

    #[error2(display("Invalid NAR basename: '{raw}'"))]
    InvalidNarBasename { raw: String, backtrace: Backtrace },

    #[error2(display("Unsupported system architecture identifier: '{raw}'"))]
    UnknownSystemArch { raw: String, backtrace: Backtrace },

    #[error2(display("运行编号必须为正整数"))]
    ZeroRunId { backtrace: Backtrace },

    #[error2(display("尝试编号必须为正整数"))]
    ZeroRunAttempt { backtrace: Backtrace },

    #[error2(display("运行编号无效"))]
    InvalidRunId {
        source: ParseIntError,
        backtrace: Backtrace,
    },

    #[error2(display("尝试编号无效"))]
    InvalidRunAttempt {
        source: ParseIntError,
        backtrace: Backtrace,
    },

    #[error2(display("作业标识为空、含首尾空白或控制字符"))]
    InvalidJobId { backtrace: Backtrace },

    #[error2(display("Runner 标识为空、含首尾空白或控制字符"))]
    InvalidRunnerId { backtrace: Backtrace },
}

#[derive(Debug, Display, EnumString, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NarInfoField {
    StorePath,
    #[strum(serialize = "URL")]
    Url,
    Compression,
    FileHash,
    FileSize,
    NarHash,
    NarSize,
    References,
    Deriver,
    Sig,
    #[strum(serialize = "CA")]
    Ca,
}

#[derive(Display, Debug, Clone, PartialEq, Eq)]
pub enum SizeField {
    FileSize,
    NarSize,
}

#[derive(Error2, Debug, Clone, PartialEq, Eq)]
#[error2(module, vis(pub))]
pub enum NarInfoParseError {
    #[error2(display("Missing mandatory narinfo field: '{field}'"))]
    MissingRequiredField {
        field: NarInfoField,
        backtrace: Backtrace,
    },

    #[error2(display("Failed to parse integer field '{field}': {source}"))]
    InvalidNumber {
        field: SizeField,
        source: ParseIntError,
        backtrace: Backtrace,
    },

    #[error2(display("Invalid URL or NAR basename: '{value}'"))]
    InvalidUrl { value: String, backtrace: Backtrace },

    #[error2(display("Deriver 无效：{value}"))]
    InvalidDeriver { value: String, backtrace: Backtrace },

    #[error2(display("narinfo 元数据无效：{source}"))]
    InvalidMetadata { source: Box<CoreError> },
    #[error2(display("{source}"))]
    Value { source: TypeError },

    #[error2(display("Field '{field}' must not be empty"))]
    EmptyField {
        field: NarInfoField,
        backtrace: Backtrace,
    },

    #[error2(display("Field '{field}' may only occur once"))]
    DuplicateField {
        field: NarInfoField,
        backtrace: Backtrace,
    },

    #[error2(display("Invalid hash in field '{field}': {source}"))]
    InvalidHash {
        field: NarInfoField,
        source: TypeError,
    },

    #[error2(display("Field '{field}' must be greater than zero"))]
    NonPositiveSize {
        field: SizeField,
        backtrace: Backtrace,
    },

    #[error2(display("Malformed narinfo line: '{value}'"))]
    MalformedLine { value: String, backtrace: Backtrace },

    #[error2(display("NarInfo content is empty or contains no valid key-value pairs"))]
    EmptyContent { backtrace: Backtrace },
}

/// 跨类型传播必须在调用处显式指定错误上下文。
///
/// ```compile_fail,E0277
/// use nixcache_core::{CoreError, StoreHash};
///
/// fn parse(input: &str) -> Result<StoreHash, CoreError> {
///     Ok(StoreHash::parse(input)?)
/// }
/// ```
#[derive(Error2, Debug, Clone, PartialEq, Eq)]
#[error2(module, vis(pub))]
pub enum CoreError {
    #[error2(display("{source}"))]
    Validation {
        source: ValidationErrors,
        backtrace: Backtrace,
    },

    #[error2(display("{source}"))]
    Type { source: TypeError },

    #[error2(display("{source}"))]
    NarInfoParse { source: NarInfoParseError },

    #[error2(display("Invalid Schema v10 root index: {source}"))]
    InvalidIndex { source: IndexError },

    #[error2(display("Invalid Schema v10 shard payload: {source}"))]
    InvalidShard { source: ShardError },

    #[error2(display("Invalid Schema v10 index entry or metadata: {source}"))]
    InvalidEntry { source: EntryError },

    #[error2(display("Invalid Schema v10 shard descriptor set: {source}"))]
    InvalidShardSet { source: ShardError },

    #[error2(display("上传时间账本无效：{source}"))]
    InvalidLedger { source: LedgerError },
    #[error2(display("Schema v10 {target} exceeds limit {limit} (actual {actual})"))]
    LimitExceeded {
        target: LimitTarget,
        limit: u64,
        actual: u64,
        backtrace: Backtrace,
    },

    #[error2(display(
        "Build receipt origin mismatch for entry {hash}: expected {expected:?}, got {actual:?}"
    ))]
    ReceiptOriginMismatch {
        hash: StoreHash,
        expected: Box<OriginMetadata>,
        actual: Option<Box<OriginMetadata>>,
        backtrace: Backtrace,
    },

    #[error2(display("Invalid BuildReceipt: {source}"))]
    InvalidReceipt { source: ReceiptError },
}

#[derive(Error2, Debug, Clone, PartialEq, Eq)]
#[error2(module, vis(pub))]
pub enum EntryError {
    #[error2(display("归档 URL 无效：{source}"))]
    Url { source: TypeError },
    #[error2(display("受控清单签名无效：{source}"))]
    Binding { source: TypeError },
    #[error2(display("构建来源引用为空、包含控制字符或首尾空白"))]
    SourceRef { backtrace: Backtrace },
    #[error2(display("官方证明的签名者名称与固定公钥不一致"))]
    OfficialSigner { backtrace: Backtrace },
    #[error2(display("Deriver 不以 .drv 结尾：{value}"))]
    Deriver {
        value: StoreBasename,
        backtrace: Backtrace,
    },
    #[error2(display("条目名称 {name} 与路径 {path} 不匹配"))]
    Name {
        name: String,
        path: Box<StorePath>,
        backtrace: Backtrace,
    },
    #[error2(display("无来源平台时必须由受控清单重建且不能指定构建来源"))]
    MissingSystem { backtrace: Backtrace },
    #[error2(display("受控清单与当前条目不一致"))]
    ManifestMismatch { backtrace: Backtrace },
    #[error2(display("绑定清单后不可追加签名"))]
    AlreadyBound { backtrace: Backtrace },
}

#[derive(Error2, Debug, Clone, PartialEq, Eq)]
#[error2(module, vis(pub))]
pub enum IndexError {
    #[error2(display("查询的 NAR 字节总量溢出"))]
    QueryBytesOverflow { backtrace: Backtrace },
    #[error2(display("索引公钥为空或包含控制字符"))]
    PublicKey { backtrace: Backtrace },
    #[error2(display("索引版本应为 {expected}，实为 {actual}"))]
    Version {
        expected: u32,
        actual: u32,
        backtrace: Backtrace,
    },
    #[error2(display("索引仓库或注册表格式无效"))]
    Target { backtrace: Backtrace },
    #[error2(display("分片 {id} 前缀无效"))]
    Prefix { id: ShardId, backtrace: Backtrace },
    #[error2(display("空分片 {id} 含非空元数据"))]
    Empty { id: ShardId, backtrace: Backtrace },
    #[error2(display("分片 {id} 大小为零"))]
    Size { id: ShardId, backtrace: Backtrace },
    #[error2(display("非空分片 {id} 缺少正文摘要"))]
    MissingBlob { id: ShardId, backtrace: Backtrace },
    #[error2(display("分片数应为 {expected}，实为 {actual}"))]
    Count {
        expected: usize,
        actual: usize,
        backtrace: Backtrace,
    },
    #[error2(display("分片 {id} 位于错误位置 {index}"))]
    Order {
        id: ShardId,
        index: usize,
        backtrace: Backtrace,
    },
    #[error2(display("索引条目数溢出"))]
    EntryOverflow { backtrace: Backtrace },
    #[error2(display("根摘要应为 {expected}，实为 {actual}"))]
    Merkle {
        expected: String,
        actual: String,
        backtrace: Backtrace,
    },
    #[error2(display("索引仓库或注册表与请求目标不符"))]
    TargetMismatch { backtrace: Backtrace },
}

#[derive(Error2, Debug, Clone, PartialEq, Eq)]
#[error2(module, vis(pub))]
pub enum ShardError {
    #[error2(display("分片版本应为 {expected}，实为 {actual}"))]
    Version {
        expected: u32,
        actual: u32,
        backtrace: Backtrace,
    },
    #[error2(display("分片 {id} 前缀无效"))]
    Prefix { id: ShardId, backtrace: Backtrace },
    #[error2(display("条目 {hash} 不属于分片 {id}"))]
    WrongShard {
        hash: StoreHash,
        id: ShardId,
        backtrace: Backtrace,
    },
    #[error2(display("条目 {hash} 的路径不匹配：{path}"))]
    Path {
        hash: StoreHash,
        path: Box<StorePath>,
        backtrace: Backtrace,
    },
    #[error2(display("分片编号应为 {expected}，实为 {actual}"))]
    Mismatch {
        expected: ShardId,
        actual: ShardId,
        backtrace: Backtrace,
    },
    #[error2(display("分片摘要应为 {expected}，实为 {actual}"))]
    Merkle {
        expected: ShardMerkleHash,
        actual: ShardMerkleHash,
        backtrace: Backtrace,
    },
    #[error2(display("分片数应为 {expected}，实为 {actual}"))]
    Count {
        expected: usize,
        actual: usize,
        backtrace: Backtrace,
    },
    #[error2(display("重复分片 {id}"))]
    Duplicate { id: ShardId, backtrace: Backtrace },
    #[error2(display("缺少分片 {id}"))]
    Missing { id: ShardId, backtrace: Backtrace },
}

#[derive(Error2, Debug, Clone, PartialEq, Eq)]
#[error2(module, vis(pub))]
pub enum ReceiptError {
    #[error2(display("回执版本应为 {expected}，实为 {actual}"))]
    Version {
        expected: u32,
        actual: u32,
        backtrace: Backtrace,
    },
    #[error2(display("上传条目 {hash} 与回执平台不一致"))]
    System {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("上传条目 {hash} 与路径 {path} 不一致"))]
    Path {
        hash: StoreHash,
        path: Box<StorePath>,
        backtrace: Backtrace,
    },
    #[error2(display("根产物 {hash} 未被捕获或重复出现"))]
    Root {
        hash: StoreHash,
        backtrace: Backtrace,
    },
}

#[derive(Error2, Debug, Clone, PartialEq, Eq)]
#[error2(module, vis(pub))]
pub enum LedgerError {
    #[error2(display("冻结轮次 {round} 晚于验收尝试 {attempt}"))]
    RetryOrder {
        round: BuildRound,
        attempt: RunAttempt,
        backtrace: Backtrace,
    },
    #[error2(display("账本更新时间早于 {time}"))]
    TimeOrder {
        time: Timestamp,
        backtrace: Backtrace,
    },
    #[error2(display("待确认的发布时间 {time} 未关联有效的上传或重建批次"))]
    Pending {
        time: Timestamp,
        backtrace: Backtrace,
    },
    #[error2(display("官方证明键 {key} 与路径散列 {actual} 不一致"))]
    OfficialKey {
        key: StoreHash,
        actual: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("未核实路径与有效路径重叠：{hash}"))]
    Unverified {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("隔离路径未登记上传时间：{hash}"))]
    Isolated {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("修复路径未登记上传时间或仍处于隔离中：{hash}"))]
    Repaired {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("清单数量 {manifests} 与上传 {uploads}、待回收 {retired} 不一致"))]
    ManifestScope {
        manifests: usize,
        uploads: usize,
        retired: usize,
        backtrace: Backtrace,
    },
    #[error2(display("相同压缩摘要的大小不一致：{digest}"))]
    ArchiveConflict {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("路径 {hash} 与上传记录的键不一致"))]
    EntryMismatch {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("路径清单被多个索引条目引用或正待回收：{digest}"))]
    ManifestConflict {
        digest: NarDigest,
        backtrace: Backtrace,
    },

    #[error2(display("保留天数必须为正整数"))]
    ZeroDays { backtrace: Backtrace },
    #[error2(display("保留天数溢出：{value}"))]
    DaysOverflow { value: u64, backtrace: Backtrace },
    #[error2(display("保留期截止时间溢出"))]
    CutoffOverflow { backtrace: Backtrace },
    #[error2(display("上传账本头部无效"))]
    Header { backtrace: Backtrace },
    #[error2(display("原始 Nix 指纹格式错误"))]
    Fingerprint { backtrace: Backtrace },
    #[error2(display("缺失正文的指纹与隔离范围不符：{hash}"))]
    FingerprintMismatch {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("压缩归档大小为零：{digest}"))]
    ZeroSize {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("已退出索引的路径引用未知清单：{digest}"))]
    UnknownManifest {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("官方路径同时出现在私有索引中：{hash}"))]
    OfficialConflict {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("捕获的路径已不存在：{hash}"))]
    MissingObserved {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("缺少上传时间：{hash}"))]
    MissingTimestamp {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("缺少归档记录：{hash}"))]
    MissingArchive {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("验收重试冻结时间无效：{value}"))]
    InvalidRetry { value: i64, backtrace: Backtrace },
}

/// 批量校验至少有两处独立失败时保留每一项，单项失败仍直接返回其具体类别。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationErrors(Vec<CoreError>);

impl std::error::Error for ValidationErrors {}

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
        _ => Err(ValidationErrors(errors).context(core_error::Validation2)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitTarget {
    ShardBytes(ShardId),
    ShardEntries(ShardId),
    NarSize(Box<StorePath>),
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
