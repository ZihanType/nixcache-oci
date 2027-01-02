use std::{
    io::{Error as IoError, ErrorKind},
    iter,
    num::ParseIntError,
    str::Utf8Error,
};

use error2::prelude::*;
use http::{
    StatusCode,
    header::{InvalidHeaderValue, ToStrError},
    uri::InvalidUri,
};
use nixcache_core::{CoreError, Repository, TypeError, json::JsonError};
use rmp_serde::{decode::Error as DecodeError, encode::Error as EncodeError};

use crate::{
    CompressionError, ContentDigest, OciTag,
    backend::{
        RegistryEndpointError,
        ghcr::{PackageError, PackageRequestError},
    },
    client::RequestOperation,
    range::RangeError,
};

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum TransportError {
    #[error2(display("传输长度越界，已计 {current} 字节，本次 {chunk} 字节"))]
    LengthOverflow {
        current: u64,
        chunk: u64,
        backtrace: Backtrace,
    },
    #[error2(display("HTTP request budget exhausted"))]
    RequestBudgetExhausted { backtrace: Backtrace },

    #[error2(display("I/O transport failure: {source}"))]
    Io {
        source: IoError,
        backtrace: Backtrace,
    },

    #[error2(display("HTTP protocol / status error: {status}"))]
    HttpStatus {
        status: StatusCode,
        backtrace: Backtrace,
    },
    #[error2(display("HTTP 请求返回 {status}"))]
    RequestStatus {
        status: StatusCode,
        source: reqwest::Error,
        backtrace: Backtrace,
    },

    #[error2(display("Network connection failed"))]
    ConnectionFailed {
        source: reqwest::Error,
        backtrace: Backtrace,
    },

    #[error2(display("Request timed out"))]
    Timeout {
        source: reqwest::Error,
        backtrace: Backtrace,
    },

    #[error2(display("Invalid request URI or redirect"))]
    InvalidUri {
        source: reqwest::Error,
        backtrace: Backtrace,
    },

    #[error2(display("Content-Length 无效：{source}"))]
    ContentLength { source: ContentLengthError },

    #[error2(display(
        "Response body from '{url}' exceeds limit {limit} bytes (observed {actual})"
    ))]
    ResponseTooLarge {
        url: String,
        limit: u64,
        actual: u64,
        backtrace: Backtrace,
    },
}

impl TransportError {
    /// reqwest 只通过标准错误链暴露底层 I/O 原因。诊断只取错误码类别，不提取 URL 或原文。
    /// `None` 表示传播链中没有系统 I/O 错误，具体传输失败仍在原错误中。
    pub fn io_kind(&self) -> Option<ErrorKind> {
        use std::error::Error;
        iter::successors(self.source(), |&source| source.source())
            .find_map(|cause| cause.downcast_ref::<IoError>().map(IoError::kind))
    }
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum TokenError {
    #[error2(display("Registry bearer token missing in response body"))]
    TokenMissingInBody { backtrace: Backtrace },

    #[error2(display("Bearer token fetch flight failed before a token was cached"))]
    FlightFailed { backtrace: Backtrace },

    #[error2(display("并发令牌交换超时，I/O 类别 {kind:?}"))]
    FlightTimeout {
        kind: Option<ErrorKind>,
        backtrace: Backtrace,
    },
    #[error2(display("并发令牌交换连接失败，I/O 类别 {kind:?}"))]
    FlightConnection {
        kind: Option<ErrorKind>,
        backtrace: Backtrace,
    },
    #[error2(display("并发令牌交换 I/O 失败，类别 {kind:?}"))]
    FlightIo {
        kind: ErrorKind,
        backtrace: Backtrace,
    },

    #[error2(display("Bearer token exchange failed with HTTP {status}"))]
    ExchangeFailed {
        realm: String,
        status: StatusCode,
        backtrace: Backtrace,
    },

    #[error2(display("Bearer token response is invalid: {source}"))]
    InvalidResponse {
        realm: String,
        source: TokenResponseError,
    },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum ContentLengthError {
    #[error2(display("响应头重复"))]
    Duplicate { backtrace: Backtrace },
    #[error2(display("无法读取文本"))]
    Unreadable {
        source: ToStrError,
        backtrace: Backtrace,
    },
    #[error2(display("长度不能带正号"))]
    Signed { backtrace: Backtrace },
    #[error2(display("无法解析非负十进制字节数"))]
    Number {
        source: ParseIntError,
        backtrace: Backtrace,
    },
}

#[derive(Error2, Debug)]
#[error2(
    display("摘要必须使用 sha256: 前缀及 64 位小写十六进制"),
    vis(pub(crate))
)]
pub struct InvalidDigest {
    backtrace: Backtrace,
    pub(crate) raw: String,
}

impl InvalidDigest {
    pub fn raw(&self) -> &str {
        &self.raw
    }
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum DigestHeaderError {
    #[error2(display("Docker-Content-Digest 重复"))]
    Duplicate { backtrace: Backtrace },
    #[error2(display("Docker-Content-Digest 无法读取文本"))]
    Unreadable {
        source: ToStrError,
        backtrace: Backtrace,
    },
    #[error2(display("Docker-Content-Digest 格式无效：{source}"))]
    Syntax { source: InvalidDigest },
    #[error2(display("ETag 重复"))]
    DuplicateEtag { backtrace: Backtrace },
    #[error2(display("ETag 无法读取文本"))]
    UnreadableEtag {
        source: ToStrError,
        backtrace: Backtrace,
    },
    #[error2(display("ETag 格式无效：{source}"))]
    EtagSyntax { source: InvalidDigest },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum DescriptorError {
    #[error2(display("{source}"))]
    Digest { source: InvalidDigest },
    #[error2(display("descriptor media type is empty"))]
    MediaType { backtrace: Backtrace },
    #[error2(display("image index mediaType is not the OCI image index type"))]
    IndexType { backtrace: Backtrace },
    #[error2(display("子清单 {digest}：image index child is not an OCI image manifest"))]
    ChildType {
        digest: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("子清单 {digest}：descriptor platform is unknown or inconsistent"))]
    Conflict {
        digest: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("子清单 {digest}：image index child has no known platform"))]
    NoPlatform {
        digest: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("子清单 {digest}：image index contains duplicate platforms"))]
    DuplicatePlatform {
        digest: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("image manifest mediaType is not the OCI image manifest type"))]
    ManifestType { backtrace: Backtrace },
    #[error2(display("manifest config has an invalid media type"))]
    ConfigType { backtrace: Backtrace },
    #[error2(display("{source}"))]
    Range { source: RangeError },
    #[error2(display("HEAD {digest} 未返回 Content-Length"))]
    MissingLength {
        digest: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("HEAD {tag} 未返回清单摘要"))]
    MissingDigest { tag: OciTag, backtrace: Backtrace },
    #[error2(display("expected a committed v10 global index and ledger"))]
    IndexLayers { backtrace: Backtrace },
    #[error2(display("生产清单缺少可表示的创建时间"))]
    IndexCreated { backtrace: Backtrace },
    #[error2(display("invalid ledger layer"))]
    Ledger { backtrace: Backtrace },
    #[error2(display("缓存包初始化标记与固定空清单不匹配"))]
    Marker { backtrace: Backtrace },
    #[error2(display("trailing bytes"))]
    TrailingBytes { backtrace: Backtrace },
    #[error2(display("expected an OCI image manifest"))]
    ExpectedManifest { backtrace: Backtrace },
    #[error2(display("unexpected ledger layer media type"))]
    LedgerType { backtrace: Backtrace },
    #[error2(display("upload ledger belongs to another cache"))]
    ForeignLedger { backtrace: Backtrace },
    #[error2(display("permission probe references unexpected data"))]
    ProbeData { backtrace: Backtrace },
    #[error2(display("cannot identify the exclusively owned permission probe version"))]
    ProbeUnverified { backtrace: Backtrace },
    #[error2(display("permission probe version still exists after deletion"))]
    ProbeRemains { backtrace: Backtrace },
    #[error2(display("not an exclusively managed retention artifact"))]
    ForeignProbe { backtrace: Backtrace },
    #[error2(display("缺少压缩大小"))]
    NoFileSize { backtrace: Backtrace },
    #[error2(display("路径、归档或 Nix 签名不符"))]
    Signature { backtrace: Backtrace },
    #[error2(display("缺少路径清单身份"))]
    NoProof { backtrace: Backtrace },
    #[error2(display("路径与归档的绑定签名不符"))]
    Binding { backtrace: Backtrace },
    #[error2(display("索引与路径清单摘要不符，预期 {expected}，实际 {actual}"))]
    ProofDigest {
        expected: ContentDigest,
        actual: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("路径清单标签 {tag} 无效"))]
    Tag { tag: OciTag, backtrace: Backtrace },
    #[error2(display("路径清单标签 {tag} 的路径哈希无效"))]
    TagHash { tag: OciTag, source: TypeError },
    #[error2(display("路径清单标签 {tag} 的归档摘要无效"))]
    TagArchive { tag: OciTag, source: TypeError },
    #[error2(display("路径清单标签 {tag} 不规范，预期 {canonical}"))]
    NoncanonicalTag {
        tag: OciTag,
        canonical: OciTag,
        backtrace: Backtrace,
    },
    #[error2(display("清单与标签路径或归档不匹配，预期 {expected}，实际 {actual}"))]
    TagMismatch {
        expected: OciTag,
        actual: OciTag,
        backtrace: Backtrace,
    },
    #[error2(display("路径清单必须有唯一归档层"))]
    PathLayer { backtrace: Backtrace },
    #[error2(display("缺少路径清单注解"))]
    NoAnnotations { backtrace: Backtrace },
    #[error2(display("缺少 narinfo"))]
    NoNarinfo { backtrace: Backtrace },
    #[error2(display("缺少独立绑定签名"))]
    NoBinding { backtrace: Backtrace },
    #[error2(display("补建后未能核实原清单 {tag}"))]
    Restore { tag: OciTag, backtrace: Backtrace },
    #[error2(display("路径绑定签名无效"))]
    BadBinding { backtrace: Backtrace },
    #[error2(display("无法回读新路径清单 {tag}"))]
    NotVisible { tag: OciTag, backtrace: Backtrace },
    #[error2(display("写入的路径清单 {tag} 与回读结果不符，预期 {expected}，实际 {actual}"))]
    ReadMismatch {
        tag: OciTag,
        expected: ContentDigest,
        actual: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("现有路径清单 {tag} 不符，禁止覆盖"))]
    Existing { tag: OciTag, backtrace: Backtrace },
    #[error2(display("MessagePack 编码失败：{source}"))]
    Encode {
        source: EncodeError,
        backtrace: Backtrace,
    },
    #[error2(display("MessagePack 解码失败：{source}"))]
    Decode {
        source: DecodeError,
        backtrace: Backtrace,
    },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum ChallengeError {
    #[error2(display("Bearer realm must be an absolute HTTP(S) URL"))]
    Realm { backtrace: Backtrace },
    #[error2(display("Bearer realm 不能用于 HTTP 请求"))]
    RealmUrl {
        source: url::ParseError,
        backtrace: Backtrace,
    },
    #[error2(display("Bearer realm URI 无效"))]
    InvalidRealm {
        source: InvalidUri,
        backtrace: Backtrace,
    },
    #[error2(display("WWW-Authenticate 不是可读文本"))]
    Header {
        source: ToStrError,
        backtrace: Backtrace,
    },
    #[error2(display("conflicting Bearer challenges"))]
    ConflictingChallenges { backtrace: Backtrace },
    #[error2(display("missing auth scheme"))]
    MissingScheme { backtrace: Backtrace },
    #[error2(display("Bearer challenge is missing realm"))]
    NoRealm { backtrace: Backtrace },
    #[error2(display("conflicting Bearer parameters"))]
    Conflict { backtrace: Backtrace },
    #[error2(display("invalid auth parameter name"))]
    InvalidName { backtrace: Backtrace },
    #[error2(display("auth parameter is missing '='"))]
    MissingEquals { backtrace: Backtrace },
    #[error2(display("conflicting duplicate auth parameter"))]
    Duplicate { backtrace: Backtrace },
    #[error2(display("trailing comma in challenge"))]
    TrailingComma { backtrace: Backtrace },
    #[error2(display("unterminated quoted auth parameter"))]
    Unterminated { backtrace: Backtrace },
    #[error2(display("empty auth parameter"))]
    Empty { backtrace: Backtrace },
    #[error2(display("token realm must use the GHCR origin"))]
    ForeignRealm { backtrace: Backtrace },
    #[error2(display("注册表请求的令牌权限超出当前目标或角色"))]
    Scope { backtrace: Backtrace },
    #[error2(display("invalid Basic authentication header"))]
    Basic {
        source: InvalidHeaderValue,
        backtrace: Backtrace,
    },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum AuthenticationError {
    #[error2(display("unexpected authentication response"))]
    Status { backtrace: Backtrace },
    #[error2(display("registry returned 401 without a Bearer challenge"))]
    Missing { backtrace: Backtrace },
    #[error2(display("Bearer challenge retry was rejected"))]
    Rejected { backtrace: Backtrace },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum DeletionError {
    #[error2(display("无法核实目标包、归属或完整的版本及标签列表，请检查权限和并发写入"))]
    Scope { backtrace: Backtrace },
    #[error2(display("确认值不匹配，请重新执行 --dry-run 并核对归属和删除范围"))]
    Confirmation { backtrace: Backtrace },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum PaginationError {
    #[error2(display("标签分页超过 {value} 页"))]
    Pages { value: usize, backtrace: Backtrace },
    #[error2(display("标签数量超过 {value}"))]
    Tags { value: usize, backtrace: Backtrace },
    #[error2(display("读取标签失败：{source}"))]
    Request { source: Box<OciError> },
    #[error2(display("读取标签时收到 HTTP {status}"))]
    Status {
        status: StatusCode,
        backtrace: Backtrace,
    },
    #[error2(display("标签页格式无效：{source}"))]
    Json { source: JsonError },
    #[error2(display("标签页重复"))]
    Repeated { backtrace: Backtrace },
    #[error2(display("标签游标没有前进"))]
    Cursor { backtrace: Backtrace },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum UploadLocationError {
    #[error2(display("上传响应未包含 Location"))]
    Missing { backtrace: Backtrace },
    #[error2(display("上传响应包含多个 Location"))]
    Duplicate { backtrace: Backtrace },
    #[error2(display("上传响应的 Location 不是可读文本"))]
    Unreadable {
        source: ToStrError,
        backtrace: Backtrace,
    },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum TokenResponseError {
    #[error2(display("令牌响应 JSON 无效"))]
    Json { source: JsonError },
    #[error2(display("令牌缺失或为空"))]
    Empty { backtrace: Backtrace },
    #[error2(display("令牌字段互相冲突"))]
    Conflict { backtrace: Backtrace },
    #[error2(display("令牌包含空白或不可见字符"))]
    Characters { backtrace: Backtrace },
    #[error2(display("令牌不是合法的 HTTP 认证头"))]
    Header {
        source: InvalidHeaderValue,
        backtrace: Backtrace,
    },
    #[error2(display("令牌有效期超出系统时钟范围"))]
    Lifetime { backtrace: Backtrace },
    #[error2(display("令牌签发时间无效"))]
    IssuedAt { backtrace: Backtrace },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum OciError {
    #[error2(display("{source}"))]
    InvalidEndpoint { source: RegistryEndpointError },

    #[error2(display("Digest mismatch for '{target}': expected {expected}, got {actual}"))]
    DigestMismatch {
        target: String,
        expected: ContentDigest,
        actual: ContentDigest,
        backtrace: Backtrace,
    },

    #[error2(display(
        "Response digest header mismatch for '{target}': header {header}, expected {expected}"
    ))]
    HeaderDigestMismatch {
        target: String,
        header: ContentDigest,
        expected: ContentDigest,
        backtrace: Backtrace,
    },

    #[error2(display("响应摘要头无效（{target}）：{source}"))]
    InvalidDigestHeader {
        target: String,
        source: DigestHeaderError,
    },

    #[error2(display("OCI 描述符无效：{source}"))]
    InvalidDescriptor { source: DescriptorError },

    #[error2(display("Size mismatch for '{target}': expected {expected}, got {actual}"))]
    SizeMismatch {
        target: String,
        expected: u64,
        actual: u64,
        backtrace: Backtrace,
    },

    #[error2(display("Size limit exceeded for '{target}': limit {limit}, observed {actual}"))]
    SizeLimitExceeded {
        target: String,
        limit: u64,
        actual: u64,
        backtrace: Backtrace,
    },

    #[error2(display("Invalid OCI authentication challenge: {source}"))]
    AuthChallengeInvalid { source: ChallengeError },

    #[error2(display(
        "OCI authentication failed during '{operation}' with HTTP {status}: {source}"
    ))]
    AuthenticationFailed {
        operation: RequestOperation,
        status: StatusCode,
        source: AuthenticationError,
    },

    #[error2(display("OCI authentication challenge retry cannot replay operation '{operation}'"))]
    AuthenticationNotReplayable {
        operation: RequestOperation,
        backtrace: Backtrace,
    },

    #[error2(display("Deletion verification failed for '{target}': {source}"))]
    DeletionVerificationFailed {
        target: Repository,
        source: DeletionError,
    },

    #[error2(display(
        "Tag pagination failed for repository '{repository}' at cursor {cursor:?} after {pages_fetched} page(s) and {collected_tags} tag(s): {source}"
    ))]
    PaginationFailed {
        repository: Repository,
        cursor: Option<OciTag>,
        pages_fetched: usize,
        collected_tags: usize,
        source: PaginationError,
    },

    #[error2(display("Only ghcr.io is supported"))]
    InvalidRegistry { backtrace: Backtrace },

    #[error2(display(
        "Expected a GitHub repository in owner/repo format without the /nix-cache package suffix"
    ))]
    InvalidRepository { backtrace: Backtrace },

    #[error2(display("无法核实 GitHub Packages 缓存包或版本：{source}"))]
    PackageUnverified { source: PackageError },

    #[error2(display("{source}"))]
    PackageRequest { source: PackageRequestError },

    #[error2(display("Target blob '{digest}' not found on registry"))]
    BlobNotFound {
        digest: ContentDigest,
        backtrace: Backtrace,
    },

    #[error2(display("Blob check (HEAD) failed with HTTP {status}"))]
    BlobCheckFailed {
        status: StatusCode,
        backtrace: Backtrace,
    },

    #[error2(display("Blob upload failed with HTTP {status}"))]
    BlobUploadFailed {
        status: StatusCode,
        backtrace: Backtrace,
    },

    #[error2(display("Blob download failed with HTTP {status}"))]
    BlobDownloadFailed {
        status: StatusCode,
        backtrace: Backtrace,
    },

    #[error2(display("Manifest push failed with HTTP {status}"))]
    ManifestPushFailed {
        status: StatusCode,
        backtrace: Backtrace,
    },

    #[error2(display("Manifest fetch failed with HTTP {status}"))]
    ManifestFetchFailed {
        status: StatusCode,
        backtrace: Backtrace,
    },

    #[error2(display("无法确认清单 {tag} 的提交，预期摘要 {expected}，实际读取 {}", actual.as_ref().map(ContentDigest::as_str).unwrap_or("标签不存在")))]
    IndexNotVisible {
        tag: OciTag,
        expected: ContentDigest,
        actual: Option<ContentDigest>,
        backtrace: Backtrace,
    },

    #[error2(display("Upload stream ended without a complete digest"))]
    UploadDigestUnavailable { backtrace: Backtrace },

    #[error2(display("{source}"))]
    UploadLocation { source: UploadLocationError },

    #[error2(display(
        "Unsupported layer media type: '{value}' (only Schema v10 Zstd media types supported)"
    ))]
    UnsupportedMediaType { value: String, backtrace: Backtrace },

    #[error2(display("Manifest JSON contains invalid UTF-8 bytes: {source}"))]
    InvalidUtf8Manifest {
        source: Utf8Error,
        backtrace: Backtrace,
    },

    #[error2(display("{source}"))]
    Token { source: TokenError },

    #[error2(display("{source}"))]
    Transport { source: TransportError },

    #[error2(display("{source}"))]
    Compression { source: CompressionError },

    #[error2(display("{source}"))]
    Core { source: CoreError },

    #[error2(display("{source}"))]
    Json { source: JsonError },

    #[error2(display("{source}"))]
    Io {
        source: IoError,
        backtrace: Backtrace,
    },
}

impl OciError {
    // 长度上限属于协议约束。转换位置已由调用处的 Transport2 记录，沿用原传播链。
    pub(crate) fn classify_limit(self) -> Self {
        if let Self::Transport {
            source:
                TransportError::ResponseTooLarge {
                    url,
                    limit,
                    actual,
                    backtrace,
                },
        } = self
        {
            Self::SizeLimitExceeded {
                target: url,
                limit,
                actual,
                backtrace,
            }
        } else {
            self
        }
    }
}
