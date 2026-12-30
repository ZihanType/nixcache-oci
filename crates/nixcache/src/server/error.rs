use std::num::TryFromIntError;
use std::{
    fmt, fs::TryLockError, io, net::AddrParseError, process::ExitStatus, str::Utf8Error,
    time::SystemTimeError,
};

use axum::http::StatusCode;
use nixcache_core::{CoreError, TypeError, json::JsonError};
use nixcache_ghcr::{OciError, TransportError};
use ring::error::Unspecified;
use serde::Serialize;
use serde_json::Error as EncodeError;
use strum::EnumDiscriminants;
use tempfile::PersistError;
use thiserror::Error;
use tokio::{sync::AcquireError, task::JoinError, time::error::Elapsed};

use super::download::{ArchiveHash, LengthMismatch, MissingBlob};
use crate::{BuilderError, credentials::CredentialError, options::CliError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum ServerCause {
    #[serde(rename = "ProxyIndexError::Isolated")]
    IndexIsolated,
    #[serde(rename = "ProxyIndexError::Integrity")]
    IndexIntegrity,
    #[serde(rename = "ProxyIndexError::Archive")]
    IndexArchive,
    #[serde(rename = "ProxyIndexError::Unavailable")]
    IndexUnavailable,
    #[serde(rename = "privateConflict")]
    PrivateConflict,
    #[serde(rename = "officialConflict")]
    OfficialConflict,
    #[serde(rename = "privateManifest")]
    PrivateManifest,
    #[serde(rename = "isolated")]
    Isolated,
    #[serde(rename = "ignoredDerivation")]
    IgnoredDerivation,
    #[serde(rename = "officialClient")]
    OfficialClient,
    #[serde(rename = "unproven")]
    Unproven,
    #[serde(rename = "AcquireError")]
    AcquireError,
    #[serde(rename = "PoisonError")]
    PoisonError,
    #[serde(rename = "contentConflict")]
    ContentConflict,
    #[serde(rename = "serverError")]
    ServerError,
    #[serde(rename = "narinfoVerification")]
    NarinfoVerification,
    #[serde(rename = "proof")]
    Proof,
    #[serde(rename = "small")]
    Small,
    #[serde(rename = "large")]
    Large,
    #[serde(rename = "unexpectedPaths")]
    UnexpectedPaths,
    #[serde(rename = "unexpectedCandidate")]
    UnexpectedCandidate,
}

#[derive(Clone, Copy, Error, Debug, PartialEq, Eq)]
pub enum ProxyIndexError {
    #[error("路径已隔离")]
    Isolated,
    #[error("缓存索引校验失败，拒绝继续")]
    Integrity,

    #[error("GHCR 只读权限不可用，请核对初始化标记、网络和 read:packages 授权")]
    Archive,

    #[error("缓存服务不可用")]
    Unavailable,
}

impl ProxyIndexError {
    pub(super) fn from_project(error: &BuilderError) -> Self {
        use BuilderError::*;
        match error {
            Oci(error) => Self::from_read(error),
            Server(error) if error.is_integrity_error() => Self::Integrity,
            Production(_) | Receipt(_) | Core(_) | NarInfo(_) | Compression(_) | Json(_) => {
                Self::Integrity
            }
            Initialization(_)
            | InitPackagePublic { .. }
            | InitPackageInternal { .. }
            | InitVisibilityUnavailable { .. } => Self::Archive,
            Server(_) | Archive(_) | Artifact(_) | Cli(_) | Export(_) | Flake(_) | Inventory(_)
            | Io(_) | Join(_) | Metrics(_) | Nix(_) | Rebuild(_) | Report(_) | Retention(_)
            | Signing(_) | Verification(_) => Self::Unavailable,
        }
    }

    pub(super) fn variant(self) -> ServerCause {
        match self {
            Self::Isolated => ServerCause::IndexIsolated,
            Self::Integrity => ServerCause::IndexIntegrity,
            Self::Archive => ServerCause::IndexArchive,
            Self::Unavailable => ServerCause::IndexUnavailable,
        }
    }

    // 只把错误类别交给个人客户端，不回显含签名地址的底层错误。
    pub(super) fn from_read(error: &OciError) -> Self {
        match error {
            OciError::DigestMismatch { .. }
            | OciError::HeaderDigestMismatch { .. }
            | OciError::InvalidDigestHeader { .. }
            | OciError::Transport {
                source: TransportError::LengthOverflow { .. },
                ..
            }
            | OciError::Transport {
                source: TransportError::ContentLength { .. },
                ..
            }
            | OciError::InvalidDescriptor { .. }
            | OciError::SizeMismatch { .. }
            | OciError::SizeLimitExceeded { .. }
            | OciError::InvalidUtf8Manifest { .. }
            | OciError::Compression { .. }
            | OciError::UnsupportedMediaType { .. }
            | OciError::Core { .. }
            | OciError::Json { .. } => Self::Integrity,
            OciError::InvalidEndpoint { .. }
            | OciError::AuthChallengeInvalid { .. }
            | OciError::AuthenticationFailed { .. }
            | OciError::AuthenticationNotReplayable { .. }
            | OciError::DeletionVerificationFailed { .. }
            | OciError::PaginationFailed { .. }
            | OciError::InvalidRegistry { .. }
            | OciError::InvalidRepository { .. }
            | OciError::PackageRequest { .. }
            | OciError::PackageUnverified { .. }
            | OciError::BlobNotFound { .. }
            | OciError::BlobCheckFailed { .. }
            | OciError::BlobUploadFailed { .. }
            | OciError::BlobDownloadFailed { .. }
            | OciError::ManifestPushFailed { .. }
            | OciError::ManifestFetchFailed { .. }
            | OciError::IndexNotVisible { .. }
            | OciError::UploadDigestUnavailable { .. }
            | OciError::UploadLocation { .. }
            | OciError::Token { .. }
            | OciError::Transport { .. }
            | OciError::Io { .. } => Self::Unavailable,
        }
    }
}

#[derive(Debug, Error)]
pub(super) enum PartError {
    #[error("归档分段长度超出可表示范围")]
    Overflow,
    #[error("归档分段长度无法在本机分配")]
    Capacity(#[from] TryFromIntError),
    #[error("归档已撤下")]
    Removed(#[source] MissingBlob),
    #[error("无法确认归档状态，{reason}")]
    ConfirmMissing {
        #[source]
        missing: MissingBlob,
        reason: ProxyIndexError,
    },
    #[error("请求私有归档失败")]
    PrivateRequest(#[source] OciError),
    #[error("读取私有归档正文失败")]
    PrivateBody(#[source] OciError),
    #[error("请求官方归档失败")]
    OfficialRequest(#[source] reqwest::Error),
    #[error("读取官方归档正文失败")]
    OfficialBody(#[source] reqwest::Error),
    #[error("归档响应状态异常，收到 {0}")]
    Status(StatusCode),
    #[error("分段响应头无效")]
    PartialHeaders(#[source] OciError),
    #[error("分段响应中的归档大小已变，{0}")]
    TotalChanged(#[source] LengthMismatch),
    #[error("分段正文过{kind}，{0}",kind=if .0.is_short(){"短"}else{"长"})]
    PartLength(#[source] LengthMismatch),
}

/// 代理内部保留来源。HTTP 响应只传递状态，不能回显上游地址或错误详情。
#[derive(Debug, Error)]
pub(super) enum DownloadError {
    #[error("归档长度或分段偏移越界，当前偏移 {offset}")]
    Overflow { offset: u64 },
    #[error("归档分段请求超时，偏移量 {offset}")]
    Timeout {
        offset: u64,
        #[source]
        source: Elapsed,
    },
    #[error("分段下载名额已关闭")]
    Slot(#[from] AcquireError),
    #[error("探测归档残片的任务失败")]
    Probe(#[from] JoinError),
    #[error("读取归档分段失败，偏移量 {offset}，{source}")]
    Part {
        offset: u64,
        #[source]
        source: PartError,
    },
    #[error("开始分段交付后收到整包响应，偏移量 {offset}")]
    UnexpectedFull { offset: u64 },
    #[error("归档过{kind}，{0}",kind=if .0.is_short(){"短"}else{"长"})]
    ArchiveLength(#[source] LengthMismatch),
    #[error("编码归档摘要失败")]
    DigestEncoding,
    #[error("归档摘要不符，预期 {expected}，实际 {actual}")]
    DigestMismatch {
        expected: ArchiveHash,
        actual: ArchiveHash,
    },
}

#[derive(Debug, Error, EnumDiscriminants)]
#[strum_discriminants(name(BuildKind), derive(Serialize))]
pub enum BuildError {
    #[error("构建计数或时间溢出")]
    CountOverflow,
    #[error("构建依赖计数与已完成路径不符")]
    Dependencies,
    #[error("缺少完整的构建轮次或作业身份")]
    MissingIdentity,
    #[error("缺少 Runner 名称、操作系统或架构")]
    MissingRunner,
    #[error("未指定构建平台")]
    MissingPlatform,
    #[error("未指定构建输入")]
    MissingInput,
    #[error("构建会话必须在 GitHub Actions 中启动")]
    OutsideActions,
    #[error("交付钩子前生产索引再次发生变化")]
    ChangedIndex,
    #[error("未找到生产索引")]
    MissingIndex,
    #[error("未提供签名密钥或密钥大小无效")]
    SigningKey,
    #[error("构建会话的仓库或可信公钥不匹配")]
    ForeignTarget,
    #[error("签名密钥与可信公钥不符")]
    WrongKey,
    #[error("构建通知通道已关闭")]
    NotificationClosed,
    #[error("路径授权通道已关闭")]
    AuthorizationClosed,
    #[error("上传记录通道已关闭")]
    RecordClosed,
    #[error("构建通知尚未排空")]
    NotDrained,
    #[error("输出回执已存在")]
    OutputExists,
    #[error("回执与登记的构建目标或轮次不一致")]
    CaptureIdentity,
    #[error("无法生成验收探针的随机值")]
    Entropy,
    #[error("本机 Store 查询返回了未请求的路径或缺少预期路径")]
    UnexpectedPaths,
    #[error("候选缺少有效的 Store 路径")]
    InvalidPath,
    #[error("复用候选超出授权范围")]
    UnexpectedCandidate,
    #[error("部分捕获路径未取得完整证据")]
    Incomplete,
    #[error("复用候选与实际内容冲突")]
    Conflict,
    #[error("未找到路径的上传裁定")]
    MissingOutcome,
    #[error("同一路径存在多个上传裁定")]
    DuplicateOutcome,
    #[error("后台存在被拒绝的路径")]
    Rejected,
    #[error("代理读取状态异常")]
    Unhealthy,
    #[error("验收探针与现有路径重复")]
    ProbeCollision,
    #[error("运行闭包缺少依赖")]
    RuntimeClosure,
    #[error("登记清单摘要不符")]
    PlanDigest,
    #[error("登记清单与本轮构建身份不符")]
    PlanIdentity,
    #[error("登记清单缺少合法的派生及输出")]
    PlanTargets,
    #[error("派生不在已登记的构建图中")]
    MissingDerivation,
    #[error("构建图中缺少已选输出")]
    MissingOutput,
    #[error("派生输出与登记路径不符")]
    OutputConflict,
    #[error("Nix 返回未请求的无效路径")]
    UnknownPath,
    #[error("单个派生输出选择器超出命令行长度预算")]
    PreviewLimit,
    #[error("预演包含未请求或重复的派生输出")]
    UnexpectedPreview,
    #[error("预演未返回全部请求的输出")]
    MissingPreview,
    #[error("构建报告缺少输出")]
    EmptyOutputs,
    #[error("构建结果与预期输出不符")]
    ReportMismatch,
    #[error("构建结果未覆盖全部已实现的选定输出")]
    Unresolved,
    #[error("失败报告与登记目标不符")]
    PartialMismatch,
    #[error("Nix 命令 {command} 执行失败，退出状态为 {status}")]
    Command { command: String, status: ExitStatus },
    #[error("构建会话返回状态 {0}")]
    Status(u8),
}

/// 完整保留同批已观察到的错误。仅在展示时逐一渲染。
#[derive(Debug)]
pub struct Failures(Vec<ProxyError>);

impl fmt::Display for Failures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, error) in self.0.iter().enumerate() {
            if i != 0 {
                f.write_str("。")?;
            }
            write!(f, "{error}")?;
        }
        Ok(())
    }
}

impl Failures {
    pub(super) fn iter(&self) -> impl Iterator<Item = &ProxyError> {
        self.0.iter()
    }

    pub(super) fn pair(first: ProxyError, second: ProxyError) -> ProxyError {
        ProxyError::Multiple(Self(vec![first, second]))
    }
    pub(super) fn check(mut errors: Vec<ProxyError>) -> Result<(), ProxyError> {
        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.remove(0)),
            _ => Err(ProxyError::Multiple(Self(errors))),
        }
    }
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("无法生成本地口令")]
    Random(#[from] Unspecified),
    #[error("无法保存本地认证文件，{0}")]
    Persist(#[from] PersistError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Error)]
pub enum PartialError {
    #[error("残片目录计数或容量越界")]
    Overflow,
    #[error("分段目录必须是实际目录")]
    NotDirectory,
    #[error("分段目录必须由当前用户持有，预期 UID {expected}，实际 UID {actual}")]
    Owner { expected: u32, actual: u32 },
    #[error("无法锁定归档残片，{0}")]
    Lock(#[from] TryLockError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Error, Debug, EnumDiscriminants)]
#[strum_discriminants(name(ProxyKind), derive(Serialize))]
pub enum ProxyError {
    #[error("无法登记本轮构建目标或处理本地构建通知，{0}")]
    Build(#[from] BuildError),
    #[error("注销未完成，请重试 auth logout。{0}")]
    Logout(#[source] Box<ProxyError>),
    #[error("{0}")]
    Multiple(Failures),
    #[error("--partial-dir 必须是绝对路径")]
    RelativePartialDir,
    #[error("--segments disk 需要 --partial-dir、--disk-limit-mib 和 --partial-ttl-hours")]
    MissingDiskSettings,
    #[error("目录参数仅适用于 --segments disk")]
    UnexpectedDiskSettings,
    #[error("个人代理仅允许监听 127.0.0.1 的指定端口")]
    PersonalAddress,
    #[error("标准输入只能用于一种凭据")]
    DuplicateStdin,
    #[error("创建本地认证文件失败：{0}")]
    SessionFile(#[source] SessionError),
    #[error("无法创建临时代理就绪文件：{0}")]
    ReadyFile(#[source] io::Error),
    #[error("本地代理会话已撤销")]
    Revoked,
    #[error("未找到绝对路径的个人主目录")]
    Home,
    #[error("个人代理目录不可用：{0}")]
    Directory(#[source] PartialError),
    #[error("残片清理失败：{0}")]
    Clear(#[source] PartialError),
    #[error("仍有 {0} 个归档残片正在使用")]
    Busy(usize),
    #[error("无法无交互读取 GHCR 凭据，已停止")]
    NonInteractive(#[source] CredentialError),
    #[error("读取凭据不可用，请解锁系统凭据库或运行 nixcache auth login")]
    Credentials(#[source] CredentialError),
    #[error("GHCR 只读令牌格式无效")]
    Token,
    #[error("临时令牌必须通过管道输入")]
    Terminal,
    #[error("读取凭据失败")]
    ReadSecret(#[source] io::Error),
    #[error("本地代理会话撤销失败：{0}")]
    Revoke(#[source] io::Error),
    #[error("系统凭据未能删除，请检查凭据库")]
    DeleteSecret(#[source] CredentialError),
    #[error("无法核实保存的 GHCR 读取凭据")]
    ReadBack,
    #[error("构建会话文件或套接字操作失败：{0}")]
    Io(#[from] io::Error),
    #[error("构建会话超时")]
    Timeout(#[from] Elapsed),
    #[error("系统时间早于 Unix 纪元")]
    Clock(#[from] SystemTimeError),
    #[error("构建任务未正常结束：{0}")]
    Join(#[from] JoinError),
    #[error("响应不是 UTF-8 文本：{0}")]
    Encoding(#[from] Utf8Error),
    #[error(transparent)]
    Json(#[from] JsonError),
    #[error("构建会话 JSON 编码失败")]
    Encode(#[from] EncodeError),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Input(#[from] TypeError),
    #[error(transparent)]
    Project(Box<BuilderError>),

    #[error(transparent)]
    Index(#[from] ProxyIndexError),

    #[error(transparent)]
    Cli(#[from] CliError),

    #[error(transparent)]
    Oci(#[from] OciError),

    #[error("Failed to initialize upstream cache client: {0}")]
    Upstream(#[from] reqwest::Error),

    #[error("TCP socket bind error: {0}")]
    Bind(#[source] io::Error),

    #[error("Socket address resolution error: {0}")]
    AddrParse(#[from] AddrParseError),

    #[error("Axum HTTP server execution error: {0}")]
    Server(#[source] io::Error),
}

impl From<BuilderError> for ProxyError {
    fn from(error: BuilderError) -> Self {
        Self::Project(Box::new(error))
    }
}

impl ProxyError {
    /// 数据校验失败使用 EX_DATAERR，供临时登录区别于可重试的凭据或网络故障。
    pub fn is_integrity_error(&self) -> bool {
        match self {
            Self::Index(ProxyIndexError::Integrity) => true,
            Self::Multiple(failures) => failures.0.iter().any(Self::is_integrity_error),
            Self::Index(
                ProxyIndexError::Isolated | ProxyIndexError::Archive | ProxyIndexError::Unavailable,
            )
            | Self::Build(_)
            | Self::Logout(_)
            | Self::RelativePartialDir
            | Self::MissingDiskSettings
            | Self::UnexpectedDiskSettings
            | Self::PersonalAddress
            | Self::DuplicateStdin
            | Self::SessionFile(_)
            | Self::ReadyFile(_)
            | Self::Revoked
            | Self::Home
            | Self::Directory(_)
            | Self::Clear(_)
            | Self::Busy(_)
            | Self::NonInteractive(_)
            | Self::Credentials(_)
            | Self::Token
            | Self::Terminal
            | Self::ReadSecret(_)
            | Self::Revoke(_)
            | Self::DeleteSecret(_)
            | Self::ReadBack
            | Self::Io(_)
            | Self::Timeout(_)
            | Self::Clock(_)
            | Self::Join(_)
            | Self::Encoding(_)
            | Self::Json(_)
            | Self::Encode(_)
            | Self::Core(_)
            | Self::Input(_)
            | Self::Project(_)
            | Self::Cli(_)
            | Self::Oci(_)
            | Self::Upstream(_)
            | Self::Bind(_)
            | Self::AddrParse(_)
            | Self::Server(_) => false,
        }
    }
}
