use error2::prelude::*;
use nixcache_core::error::core_error;
use std::{
    io::{Error as IoError, ErrorKind},
    iter,
    num::ParseIntError,
    str::Utf8Error,
};

use http::{
    StatusCode,
    header::{InvalidHeaderValue, ToStrError},
    uri::InvalidUri,
};
use nixcache_core::json::JsonError;
use nixcache_core::{CoreError, Repository, TypeError};
use rmp_serde::{decode::Error as DecodeError, encode::Error as EncodeError};
use thiserror::Error;

use crate::{
    CompressionError, ContentDigest, OciTag,
    backend::{
        RegistryEndpointError,
        ghcr::{PackageError, PackageRequestError},
    },
    client::RequestOperation,
    range::RangeError,
};

#[derive(Error, Debug)]
pub enum TransportError {
    #[error("传输长度越界，已计 {current} 字节，本次 {chunk} 字节")]
    LengthOverflow { current: u64, chunk: u64 },
    #[error("HTTP request budget exhausted")]
    RequestBudgetExhausted,

    #[error("I/O transport failure: {0}")]
    Io(#[from] IoError),

    #[error("HTTP protocol / status error: {status}")]
    HttpStatus {
        status: StatusCode,
        #[source]
        source: Option<reqwest::Error>,
    },

    #[error("Network connection failed")]
    ConnectionFailed {
        #[source]
        source: reqwest::Error,
    },

    #[error("Request timed out")]
    Timeout {
        #[source]
        source: reqwest::Error,
    },

    #[error("Invalid request URI or redirect")]
    InvalidUri {
        #[source]
        source: reqwest::Error,
    },

    #[error("Content-Length 无效：{0}")]
    ContentLength(#[from] ContentLengthError),

    #[error("Response body from '{url}' exceeds limit {limit} bytes (observed {actual})")]
    ResponseTooLarge {
        url: String,
        limit: u64,
        actual: u64,
    },
}

impl TransportError {
    /// reqwest 只通过标准错误链暴露底层 I/O 原因。诊断只取错误码类别，不提取 URL 或原文。
    pub fn io_kind(&self) -> Option<ErrorKind> {
        use std::error::Error;
        iter::successors(self.source(), |&source| source.source())
            .find_map(|cause| cause.downcast_ref::<IoError>().map(IoError::kind))
    }
}

#[derive(Error, Debug)]
pub enum TokenError {
    #[error("Registry bearer token missing in response body")]
    TokenMissingInBody,

    #[error("Bearer token fetch flight failed before a token was cached")]
    FlightFailed,

    #[error("Bearer token exchange failed with HTTP {status}")]
    ExchangeFailed { realm: String, status: StatusCode },

    #[error("Bearer token response is invalid: {details}")]
    InvalidResponse {
        realm: String,
        #[source]
        details: TokenResponseError,
    },
}

#[derive(Error, Debug)]
pub enum ContentLengthError {
    #[error("响应头重复")]
    Duplicate,
    #[error("无法读取文本")]
    Unreadable(#[source] ToStrError),
    #[error("长度不能带正号")]
    Signed,
    #[error("无法解析非负十进制字节数")]
    Number(#[source] ParseIntError),
}

#[derive(Error, Debug)]
#[error("摘要必须使用 sha256: 前缀及 64 位小写十六进制")]
pub struct InvalidDigest {
    pub(crate) raw: String,
}

impl InvalidDigest {
    pub fn raw(&self) -> &str {
        &self.raw
    }
}

#[derive(Error, Debug)]
pub enum DigestHeaderError {
    #[error("Docker-Content-Digest 重复")]
    Duplicate,
    #[error("Docker-Content-Digest 无法读取文本")]
    Unreadable(#[source] ToStrError),
    #[error("Docker-Content-Digest 格式无效：{0}")]
    Syntax(#[source] InvalidDigest),
    #[error("ETag 重复")]
    DuplicateEtag,
    #[error("ETag 无法读取文本")]
    UnreadableEtag(#[source] ToStrError),
    #[error("ETag 格式无效：{0}")]
    EtagSyntax(#[source] InvalidDigest),
}

#[derive(Error, Debug)]
pub enum DescriptorError {
    #[error(transparent)]
    Digest(#[from] InvalidDigest),
    #[error("descriptor media type is empty")]
    MediaType,
    #[error("image index mediaType is not the OCI image index type")]
    IndexType,
    #[error("子清单 {0}：image index child is not an OCI image manifest")]
    ChildType(ContentDigest),
    #[error("子清单 {0}：descriptor platform is unknown or inconsistent")]
    Conflict(ContentDigest),
    #[error("子清单 {0}：image index child has no known platform")]
    NoPlatform(ContentDigest),
    #[error("子清单 {0}：image index contains duplicate platforms")]
    DuplicatePlatform(ContentDigest),
    #[error("image manifest mediaType is not the OCI image manifest type")]
    ManifestType,
    #[error("manifest config has an invalid media type")]
    ConfigType,
    #[error(transparent)]
    Range(#[from] RangeError),
    #[error("HEAD {0} 未返回 Content-Length")]
    MissingLength(ContentDigest),
    #[error("HEAD {0} 未返回清单摘要")]
    MissingDigest(OciTag),
    #[error("expected a committed v10 global index and ledger")]
    IndexLayers,
    #[error("生产清单缺少可表示的创建时间")]
    IndexCreated,
    #[error("invalid ledger layer")]
    Ledger,
    #[error("缓存包初始化标记与固定空清单不匹配")]
    Marker,
    #[error("trailing bytes")]
    TrailingBytes,
    #[error("expected an OCI image manifest")]
    ExpectedManifest,
    #[error("unexpected ledger layer media type")]
    LedgerType,
    #[error("upload ledger belongs to another cache")]
    ForeignLedger,
    #[error("permission probe references unexpected data")]
    ProbeData,
    #[error("cannot identify the exclusively owned permission probe version")]
    ProbeUnverified,
    #[error("permission probe version still exists after deletion")]
    ProbeRemains,
    #[error("not an exclusively managed retention artifact")]
    ForeignProbe,
    #[error("缺少压缩大小")]
    NoFileSize,
    #[error("路径、归档或 Nix 签名不符")]
    Signature,
    #[error("缺少路径清单身份")]
    NoProof,
    #[error("路径与归档的绑定签名不符")]
    Binding,
    #[error("索引与路径清单摘要不符，预期 {expected}，实际 {actual}")]
    ProofDigest {
        expected: ContentDigest,
        actual: ContentDigest,
    },
    #[error("路径清单标签 {0} 无效")]
    Tag(OciTag),
    #[error("路径清单标签 {tag} 的路径哈希无效")]
    TagHash {
        tag: OciTag,
        #[source]
        source: TypeError,
    },
    #[error("路径清单标签 {tag} 的归档摘要无效")]
    TagArchive {
        tag: OciTag,
        #[source]
        source: TypeError,
    },
    #[error("路径清单标签 {tag} 不规范，预期 {canonical}")]
    NoncanonicalTag { tag: OciTag, canonical: OciTag },
    #[error("清单与标签路径或归档不匹配，预期 {expected}，实际 {actual}")]
    TagMismatch { expected: OciTag, actual: OciTag },
    #[error("路径清单必须有唯一归档层")]
    PathLayer,
    #[error("缺少路径清单注解")]
    NoAnnotations,
    #[error("缺少 narinfo")]
    NoNarinfo,
    #[error("缺少独立绑定签名")]
    NoBinding,
    #[error("补建后未能核实原清单 {0}")]
    Restore(OciTag),
    #[error("路径绑定签名无效")]
    BadBinding,
    #[error("无法回读新路径清单 {0}")]
    NotVisible(OciTag),
    #[error("写入的路径清单 {tag} 与回读结果不符，预期 {expected}，实际 {actual}")]
    ReadMismatch {
        tag: OciTag,
        expected: ContentDigest,
        actual: ContentDigest,
    },
    #[error("现有路径清单 {0} 不符，禁止覆盖")]
    Existing(OciTag),
    #[error("MessagePack 编码失败：{0}")]
    Encode(#[source] EncodeError),
    #[error("MessagePack 解码失败：{0}")]
    Decode(#[source] DecodeError),
}

#[derive(Error, Debug)]
pub enum ChallengeError {
    #[error("Bearer realm must be an absolute HTTP(S) URL")]
    Realm,
    #[error("Bearer realm URI 无效")]
    InvalidRealm(#[source] InvalidUri),
    #[error("WWW-Authenticate 不是可读文本")]
    Header(#[source] ToStrError),
    #[error("conflicting Bearer challenges")]
    ConflictingChallenges,
    #[error("missing auth scheme")]
    MissingScheme,
    #[error("Bearer challenge is missing realm")]
    NoRealm,
    #[error("conflicting Bearer parameters")]
    Conflict,
    #[error("invalid auth parameter name")]
    InvalidName,
    #[error("auth parameter is missing '='")]
    MissingEquals,
    #[error("conflicting duplicate auth parameter")]
    Duplicate,
    #[error("trailing comma in challenge")]
    TrailingComma,
    #[error("unterminated quoted auth parameter")]
    Unterminated,
    #[error("empty auth parameter")]
    Empty,
    #[error("token realm must use the GHCR origin")]
    ForeignRealm,
    #[error("invalid Basic authentication header")]
    Basic(#[source] InvalidHeaderValue),
}

#[derive(Error, Debug)]
pub enum AuthenticationError {
    #[error("unexpected authentication response")]
    Status,
    #[error("registry returned 401 without a Bearer challenge")]
    Missing,
    #[error("Bearer challenge retry was rejected")]
    Rejected,
}

#[derive(Error, Debug)]
pub enum DeletionError {
    #[error("无法核实目标包、归属或完整的版本及标签列表，请检查权限和并发写入")]
    Scope,
    #[error("确认值不匹配，请重新执行 --dry-run 并核对归属和删除范围")]
    Confirmation,
}

#[derive(Error, Debug)]
pub enum PaginationError {
    #[error("标签分页超过 {0} 页")]
    Pages(usize),
    #[error("标签数量超过 {0}")]
    Tags(usize),
    #[error("读取标签失败：{0}")]
    Request(#[source] Box<OciError>),
    #[error("读取标签时收到 HTTP {0}")]
    Status(StatusCode),
    #[error("标签页格式无效：{0}")]
    Json(#[source] JsonError),
    #[error("标签页重复")]
    Repeated,
    #[error("标签游标没有前进")]
    Cursor,
}

#[derive(Error, Debug)]
pub enum UploadLocationError {
    #[error("上传响应未包含 Location")]
    Missing,
    #[error("上传响应包含多个 Location")]
    Duplicate,
    #[error("上传响应的 Location 不是可读文本")]
    Unreadable(#[source] ToStrError),
}

#[derive(Error, Debug)]
pub enum TokenResponseError {
    #[error("令牌响应 JSON 无效")]
    Json(#[source] JsonError),
    #[error("令牌缺失或为空")]
    Empty,
    #[error("令牌字段互相冲突")]
    Conflict,
    #[error("令牌包含空白或不可见字符")]
    Characters,
    #[error("令牌不是合法的 HTTP 认证头")]
    Header(#[source] InvalidHeaderValue),
    #[error("令牌有效期超出系统时钟范围")]
    Lifetime,
    #[error("令牌签发时间无效")]
    IssuedAt,
}

#[derive(Error, Debug)]
pub enum OciError {
    #[error(transparent)]
    InvalidEndpoint(#[from] RegistryEndpointError),

    #[error("Digest mismatch for '{target}': expected {expected}, got {actual}")]
    DigestMismatch {
        target: String,
        expected: ContentDigest,
        actual: ContentDigest,
    },

    #[error("Response digest header mismatch for '{target}': header {header}, expected {expected}")]
    HeaderDigestMismatch {
        target: String,
        header: ContentDigest,
        expected: ContentDigest,
    },

    #[error("响应摘要头无效（{target}）：{source}")]
    InvalidDigestHeader {
        target: String,
        #[source]
        source: DigestHeaderError,
    },

    #[error("OCI 描述符无效：{0}")]
    InvalidDescriptor(#[from] DescriptorError),

    #[error("Size mismatch for '{target}': expected {expected}, got {actual}")]
    SizeMismatch {
        target: String,
        expected: u64,
        actual: u64,
    },

    #[error("Size limit exceeded for '{target}': limit {limit}, observed {actual}")]
    SizeLimitExceeded {
        target: String,
        limit: u64,
        actual: u64,
    },

    #[error("Invalid OCI authentication challenge: {details}")]
    AuthChallengeInvalid {
        #[source]
        details: ChallengeError,
    },

    #[error("OCI authentication failed during '{operation}' with HTTP {status}: {details}")]
    AuthenticationFailed {
        operation: RequestOperation,
        status: StatusCode,
        #[source]
        details: AuthenticationError,
    },

    #[error("OCI authentication challenge retry cannot replay operation '{operation}'")]
    AuthenticationNotReplayable { operation: RequestOperation },

    #[error("Deletion verification failed for '{target}': {details}")]
    DeletionVerificationFailed {
        target: Repository,
        #[source]
        details: DeletionError,
    },

    #[error(
        "Tag pagination failed for repository '{repository}' at cursor {cursor:?} after {pages_fetched} page(s) and {collected_tags} tag(s): {details}"
    )]
    PaginationFailed {
        repository: Repository,
        cursor: Option<OciTag>,
        pages_fetched: usize,
        collected_tags: usize,
        #[source]
        details: PaginationError,
    },

    #[error("Only ghcr.io is supported")]
    InvalidRegistry,

    #[error(
        "Expected a GitHub repository in owner/repo format without the /nix-cache package suffix"
    )]
    InvalidRepository,

    #[error("无法核实 GitHub Packages 缓存包或版本：{0}")]
    PackageUnverified(#[from] PackageError),

    #[error(transparent)]
    PackageRequest(#[from] PackageRequestError),

    #[error("Target blob '{digest}' not found on registry")]
    BlobNotFound { digest: ContentDigest },

    #[error("Blob check (HEAD) failed with HTTP {0}")]
    BlobCheckFailed(StatusCode),

    #[error("Blob upload failed with HTTP {0}")]
    BlobUploadFailed(StatusCode),

    #[error("Blob download failed with HTTP {0}")]
    BlobDownloadFailed(StatusCode),

    #[error("Manifest push failed with HTTP {0}")]
    ManifestPushFailed(StatusCode),

    #[error("Manifest fetch failed with HTTP {0}")]
    ManifestFetchFailed(StatusCode),

    #[error("无法确认清单 {tag} 的提交，预期摘要 {expected}，实际读取 {}", .actual.as_ref().map(ContentDigest::as_str).unwrap_or("标签不存在"))]
    IndexNotVisible {
        tag: OciTag,
        expected: ContentDigest,
        actual: Option<ContentDigest>,
    },

    #[error("Upload stream ended without a complete digest")]
    UploadDigestUnavailable,

    #[error(transparent)]
    UploadLocation(#[from] UploadLocationError),

    #[error("Unsupported layer media type: '{0}' (only Schema v10 Zstd media types supported)")]
    UnsupportedMediaType(String),

    #[error("Manifest JSON contains invalid UTF-8 bytes: {0}")]
    InvalidUtf8Manifest(#[from] Utf8Error),

    #[error(transparent)]
    Token(#[from] TokenError),

    #[error(transparent)]
    Transport(TransportError),

    #[error(transparent)]
    Compression(#[from] CompressionError),

    #[error(transparent)]
    Core(#[from] CoreError),

    #[error(transparent)]
    Json(#[from] JsonError),

    #[error(transparent)]
    Io(#[from] IoError),
}

impl From<TransportError> for OciError {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::ResponseTooLarge { url, limit, actual } => Self::SizeLimitExceeded {
                target: url,
                limit,
                actual,
            },
            other @ (TransportError::LengthOverflow { .. }
            | TransportError::RequestBudgetExhausted
            | TransportError::Io(_)
            | TransportError::HttpStatus { .. }
            | TransportError::ConnectionFailed { .. }
            | TransportError::Timeout { .. }
            | TransportError::InvalidUri { .. }
            | TransportError::ContentLength(_)) => Self::Transport(other),
        }
    }
}

impl From<TypeError> for OciError {
    fn from(err: TypeError) -> Self {
        Self::Core(err.context(core_error::Type2))
    }
}
