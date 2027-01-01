use crate::{error::CommandStderr, terminal::TerminalError};
use error2::prelude::*;
use nixcache_core::diagnostic;
use std::num::TryFromIntError;
use std::{
    fmt, fs::TryLockError, io, net::AddrParseError, process::ExitStatus, str::Utf8Error,
    time::SystemTimeError,
};

use super::health::Reason;
use axum::http::StatusCode;
use nixcache_core::{CoreError, NarInfoParseError, TypeError, json::JsonError};
use nixcache_ghcr::{OciError, TokenError, TransportError};
use ring::error::Unspecified;
use serde::Serialize;
use serde_json::Error as EncodeError;
use strum::EnumDiscriminants;
use tempfile::PersistError;
use tokio::{sync::AcquireError, task::JoinError, time::error::Elapsed};

use super::download::{ArchiveHash, LengthMismatch};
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

#[derive(Clone, Error2, Debug)]
#[error2(module, vis(pub))]
pub enum ProxyIndexError {
    #[error2(display("{reason}"))]
    Remote {
        reason: Reason,
        backtrace: Backtrace,
    },
    #[error2(display("narinfo 校验失败，{source}"))]
    Narinfo { source: NarInfoParseError },
    #[error2(display("路径已隔离"))]
    Isolated { backtrace: Backtrace },
    #[error2(display("缓存索引校验失败，拒绝继续"))]
    Integrity { backtrace: Backtrace },

    #[error2(display("GHCR 只读权限不可用，请核对初始化标记、网络和 read:packages 授权"))]
    Archive { backtrace: Backtrace },

    #[error2(display("缓存服务不可用"))]
    Unavailable { backtrace: Backtrace },
}

impl ProxyIndexError {
    pub(super) fn is_integrity(&self) -> bool {
        self.reason().integrity()
    }

    #[track_caller]
    pub(super) fn from_project(error: &BuilderError) -> Self {
        use crate::diagnostic::render;
        use BuilderError::*;
        // 公开代理状态只携带分类，完整来源留在本地或受保护的诊断中。
        diagnostic!("核实缓存索引失败\n{}", render(error));
        match error {
            Oci { source: error, .. } => Self::from_read(error),
            Production { .. } | Receipt { .. } | Core { .. } | Compression { .. } | Json { .. } => {
                proxy_index_error::Integrity2.build()
            }
            Initialization { .. }
            | InitPackagePublic { .. }
            | InitPackageInternal { .. }
            | InitVisibilityUnavailable { .. } => proxy_index_error::Archive2.build(),
            Credentials { .. }
            | Archive { .. }
            | Artifact { .. }
            | Cli { .. }
            | Export { .. }
            | Flake { .. }
            | Inventory { .. }
            | Io { .. }
            | Join { .. }
            | Metrics { .. }
            | Nix { .. }
            | Rebuild { .. }
            | Report { .. }
            | Retention { .. }
            | Signing { .. }
            | Verification { .. } => proxy_index_error::Unavailable2.build(),
        }
    }

    pub(super) fn variant(&self) -> ServerCause {
        match self {
            Self::Isolated { .. } => ServerCause::IndexIsolated,
            Self::Integrity { .. } | Self::Narinfo { .. } => ServerCause::IndexIntegrity,
            Self::Archive { .. } => ServerCause::IndexArchive,
            Self::Remote { .. } | Self::Unavailable { .. } => ServerCause::IndexUnavailable,
        }
    }

    // 只把错误类别交给个人客户端，不回显含签名地址的底层错误。
    #[track_caller]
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
            | OciError::Json { .. } => proxy_index_error::Integrity2.build(),
            OciError::Token {
                source: TokenError::FlightTimeout { .. },
                ..
            }
            | OciError::Transport {
                source: TransportError::Timeout { .. },
                ..
            } => proxy_index_error::Remote2 {
                reason: Reason::Timeout,
            }
            .build(),
            OciError::Token {
                source: TokenError::FlightConnection { .. },
                ..
            }
            | OciError::Transport {
                source: TransportError::ConnectionFailed { .. },
                ..
            } => proxy_index_error::Remote2 {
                reason: Reason::Connection,
            }
            .build(),
            OciError::Transport {
                source:
                    TransportError::HttpStatus { status, .. }
                    | TransportError::RequestStatus { status, .. },
                ..
            }
            | OciError::Token {
                source: TokenError::ExchangeFailed { status, .. },
                ..
            }
            | OciError::ManifestFetchFailed { status, .. }
            | OciError::AuthenticationFailed { status, .. }
            | OciError::BlobCheckFailed { status, .. }
            | OciError::BlobDownloadFailed { status, .. }
            | OciError::ManifestPushFailed { status, .. }
            | OciError::BlobUploadFailed { status, .. } => proxy_index_error::Remote2 {
                reason: Reason::Registry { status: *status },
            }
            .build(),
            OciError::PackageRequest { source, .. } => proxy_index_error::Remote2 {
                reason: Reason::Registry {
                    status: source.status(),
                },
            }
            .build(),
            OciError::InvalidEndpoint { .. }
            | OciError::AuthChallengeInvalid { .. }
            | OciError::AuthenticationNotReplayable { .. }
            | OciError::DeletionVerificationFailed { .. }
            | OciError::PaginationFailed { .. }
            | OciError::InvalidRegistry { .. }
            | OciError::InvalidRepository { .. }
            | OciError::PackageUnverified { .. }
            | OciError::BlobNotFound { .. }
            | OciError::IndexNotVisible { .. }
            | OciError::UploadDigestUnavailable { .. }
            | OciError::UploadLocation { .. }
            | OciError::Token { .. }
            | OciError::Transport { .. }
            | OciError::Io { .. } => proxy_index_error::Unavailable2.build(),
        }
    }
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub(super) enum PartError {
    #[error2(display("归档分段长度超出可表示范围"))]
    Overflow { backtrace: Backtrace },
    #[error2(display("归档分段长度无法在本机分配"))]
    Capacity {
        source: TryFromIntError,
        backtrace: Backtrace,
    },
    #[error2(display("归档已撤下"))]
    Removed { source: OciError },
    #[error2(display("无法确认归档状态，{reason}"))]
    ConfirmMissing {
        source: Box<OciError>,
        reason: ProxyIndexError,
    },
    #[error2(display("请求私有归档失败"))]
    PrivateRequest { source: OciError },
    #[error2(display("读取私有归档正文失败"))]
    PrivateBody { source: OciError },
    #[error2(display("请求官方归档失败"))]
    OfficialRequest {
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("读取官方归档正文失败"))]
    OfficialBody {
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("归档响应状态异常，收到 {status}"))]
    Status {
        status: StatusCode,
        backtrace: Backtrace,
    },
    #[error2(display("分段响应头无效"))]
    PartialHeaders { source: OciError },
    #[error2(display("分段响应中的归档大小已变，{source}"))]
    TotalChanged {
        source: LengthMismatch,
        backtrace: Backtrace,
    },
    #[error2(display("分段正文过{kind}，{source}",kind=if source.is_short(){"短"}else{"长"}))]
    PartLength {
        source: LengthMismatch,
        backtrace: Backtrace,
    },
}

/// 代理内部保留来源。HTTP 响应只传递状态，不能回显上游地址或错误详情。
#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub(super) enum DownloadError {
    #[error2(display("归档长度或分段偏移越界，当前偏移 {offset}"))]
    Overflow { offset: u64, backtrace: Backtrace },
    #[error2(display("归档分段请求超时"))]
    Timeout {
        offset: u64,
        source: Elapsed,
        backtrace: Backtrace,
    },
    #[error2(display("分段下载名额已关闭"))]
    Slot {
        source: AcquireError,
        backtrace: Backtrace,
    },
    #[error2(display("探测归档残片的任务失败"))]
    Probe {
        source: JoinError,
        backtrace: Backtrace,
    },
    #[error2(display("读取归档分段失败，{source}"))]
    Part { offset: u64, source: PartError },
    #[error2(display("开始分段交付后收到整包响应，偏移量 {offset}"))]
    UnexpectedFull { offset: u64, backtrace: Backtrace },
    #[error2(display("归档过{kind}，{source}",kind=if source.is_short(){"短"}else{"长"}))]
    ArchiveLength {
        source: LengthMismatch,
        backtrace: Backtrace,
    },
    #[error2(display("编码归档摘要失败"))]
    DigestEncoding { backtrace: Backtrace },
    #[error2(display("归档摘要不符，预期 {expected}，实际 {actual}"))]
    DigestMismatch {
        expected: ArchiveHash,
        actual: ArchiveHash,
        backtrace: Backtrace,
    },
}

#[derive(Debug, Error2, EnumDiscriminants)]
#[error2(module, vis(pub))]
#[strum_discriminants(name(BuildKind), derive(Serialize))]
pub enum BuildError {
    #[error2(display("构建进程退出，{status}"))]
    NixBuild {
        status: ExitStatus,
        backtrace: Backtrace,
    },
    #[error2(display("没有可用的构建事件流"))]
    EventStream { backtrace: Backtrace },
    #[error2(display("构建计数或时间溢出"))]
    CountOverflow { backtrace: Backtrace },
    #[error2(display("构建依赖计数与已完成路径不符"))]
    Dependencies { backtrace: Backtrace },
    #[error2(display("缺少完整的构建轮次或作业身份"))]
    MissingIdentity { backtrace: Backtrace },
    #[error2(display("缺少 Runner 名称、操作系统或架构"))]
    MissingRunner { backtrace: Backtrace },
    #[error2(display("未指定构建平台"))]
    MissingPlatform { backtrace: Backtrace },
    #[error2(display("未指定构建输入"))]
    MissingInput { backtrace: Backtrace },
    #[error2(display("构建会话必须在 GitHub Actions 中启动"))]
    OutsideActions { backtrace: Backtrace },
    #[error2(display("交付钩子前生产索引再次发生变化"))]
    ChangedIndex { backtrace: Backtrace },
    #[error2(display("未找到生产索引"))]
    MissingIndex { backtrace: Backtrace },
    #[error2(display("未提供签名密钥或密钥大小无效"))]
    SigningKey { backtrace: Backtrace },
    #[error2(display("构建会话的仓库或可信公钥不匹配"))]
    ForeignTarget { backtrace: Backtrace },
    #[error2(display("签名密钥与可信公钥不符"))]
    WrongKey { backtrace: Backtrace },
    #[error2(display("构建通知通道已关闭"))]
    NotificationClosed { backtrace: Backtrace },
    #[error2(display("路径授权通道已关闭"))]
    AuthorizationClosed { backtrace: Backtrace },
    #[error2(display("上传记录通道已关闭"))]
    RecordClosed { backtrace: Backtrace },
    #[error2(display("构建通知尚未排空"))]
    NotDrained { backtrace: Backtrace },
    #[error2(display("输出回执已存在"))]
    OutputExists { backtrace: Backtrace },
    #[error2(display("回执与登记的构建目标或轮次不一致"))]
    CaptureIdentity { backtrace: Backtrace },
    #[error2(display("无法生成验收探针的随机值"))]
    Entropy { backtrace: Backtrace },
    #[error2(display("本机 Store 查询返回了未请求的路径或缺少预期路径"))]
    UnexpectedPaths { backtrace: Backtrace },
    #[error2(display("候选缺少有效的 Store 路径"))]
    InvalidPath { backtrace: Backtrace },
    #[error2(display("复用候选超出授权范围"))]
    UnexpectedCandidate { backtrace: Backtrace },
    #[error2(display("部分捕获路径未取得完整证据"))]
    Incomplete { backtrace: Backtrace },
    #[error2(display("复用候选与实际内容冲突"))]
    Conflict { backtrace: Backtrace },
    #[error2(display("未找到路径的上传裁定"))]
    MissingOutcome { backtrace: Backtrace },
    #[error2(display("同一路径存在多个上传裁定"))]
    DuplicateOutcome { backtrace: Backtrace },
    #[error2(display("后台存在被拒绝的路径"))]
    Rejected { backtrace: Backtrace },
    #[error2(display("代理读取状态异常"))]
    Unhealthy { backtrace: Backtrace },
    #[error2(display("验收探针与现有路径重复"))]
    ProbeCollision { backtrace: Backtrace },
    #[error2(display("运行闭包缺少依赖"))]
    RuntimeClosure { backtrace: Backtrace },
    #[error2(display("登记清单摘要不符"))]
    PlanDigest { backtrace: Backtrace },
    #[error2(display("登记清单与本轮构建身份不符"))]
    PlanIdentity { backtrace: Backtrace },
    #[error2(display("登记清单缺少合法的派生及输出"))]
    PlanTargets { backtrace: Backtrace },
    #[error2(display("派生不在已登记的构建图中"))]
    MissingDerivation { backtrace: Backtrace },
    #[error2(display("构建图中缺少已选输出"))]
    MissingOutput { backtrace: Backtrace },
    #[error2(display("派生输出与登记路径不符"))]
    OutputConflict { backtrace: Backtrace },
    #[error2(display("Nix 返回未请求的无效路径"))]
    UnknownPath { backtrace: Backtrace },
    #[error2(display("单个派生输出选择器超出命令行长度预算"))]
    PreviewLimit { backtrace: Backtrace },
    #[error2(display("预演包含未请求或重复的派生输出"))]
    UnexpectedPreview { backtrace: Backtrace },
    #[error2(display("预演未返回全部请求的输出"))]
    MissingPreview { backtrace: Backtrace },
    #[error2(display("构建报告缺少输出"))]
    EmptyOutputs { backtrace: Backtrace },
    #[error2(display("构建结果与预期输出不符"))]
    ReportMismatch { backtrace: Backtrace },
    #[error2(display("构建结果未覆盖全部已实现的选定输出"))]
    Unresolved { backtrace: Backtrace },
    #[error2(display("失败报告与登记目标不符"))]
    PartialMismatch { backtrace: Backtrace },
    #[error2(display("Nix 命令 {command} 执行失败，退出状态为 {status}"))]
    Command {
        command: String,
        status: ExitStatus,
        stderr: CommandStderr,
        backtrace: Backtrace,
    },
    #[error2(display("构建会话返回状态 {value}"))]
    Status { value: u8, backtrace: Backtrace },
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
    pub(crate) fn iter(&self) -> impl Iterator<Item = &ProxyError> {
        self.0.iter()
    }

    pub(super) fn pair(first: ProxyError, second: ProxyError) -> ProxyError {
        proxy_error::Multiple2 {
            value: Self(vec![first, second]),
        }
        .build()
    }
    pub(super) fn check(mut errors: Vec<ProxyError>) -> Result<(), ProxyError> {
        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.remove(0)),
            _ => proxy_error::Multiple2 {
                value: Self(errors),
            }
            .fail(),
        }
    }
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum SessionError {
    #[error2(display("本地代理会话文件已被替换"))]
    Replaced { backtrace: Backtrace },
    #[error2(display("无法生成本地口令"))]
    Random {
        source: Unspecified,
        backtrace: Backtrace,
    },
    #[error2(display("无法保存本地认证文件，{source}"))]
    Persist {
        source: PersistError,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum PartialError {
    #[error2(display("归档残片不是普通文件"))]
    NotFile { backtrace: Backtrace },
    #[error2(display("无法提交归档残片"))]
    Persist {
        source: PersistError,
        backtrace: Backtrace,
    },
    #[error2(display("残片目录计数或容量越界"))]
    Overflow { backtrace: Backtrace },
    #[error2(display("分段目录必须是实际目录"))]
    NotDirectory { backtrace: Backtrace },
    #[error2(display("分段目录必须由当前用户持有，预期 UID {expected}，实际 UID {actual}"))]
    Owner {
        expected: u32,
        actual: u32,
        backtrace: Backtrace,
    },
    #[error2(display("无法锁定归档残片，{source}"))]
    Lock {
        source: TryLockError,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
}

#[derive(Error2, Debug, EnumDiscriminants)]
#[error2(module, vis(pub))]
#[strum_discriminants(name(ProxyKind), derive(Serialize))]
pub enum ProxyError {
    #[error2(display("代理状态内容无效，第 {line} 行，第 {column} 列"))]
    InvalidStatus {
        line: usize,
        column: usize,
        backtrace: Backtrace,
    },
    #[error2(display("代理状态响应过长"))]
    StatusTooLarge { backtrace: Backtrace },
    #[error2(display("无法登记本轮构建目标或处理本地构建通知，{source}"))]
    Build { source: BuildError },
    #[error2(display("注销未完成，请重试 auth logout。{source}"))]
    Logout { source: Box<ProxyError> },
    #[error2(display("{value}"))]
    Multiple {
        value: Failures,
        backtrace: Backtrace,
    },
    #[error2(display("--partial-dir 必须是绝对路径"))]
    RelativePartialDir { backtrace: Backtrace },
    #[error2(display(
        "--segments disk 需要 --partial-dir、--disk-limit-mib 和 --partial-ttl-hours"
    ))]
    MissingDiskSettings { backtrace: Backtrace },
    #[error2(display("目录参数仅适用于 --segments disk"))]
    UnexpectedDiskSettings { backtrace: Backtrace },
    #[error2(display("个人代理仅允许监听 127.0.0.1 的指定端口"))]
    PersonalAddress { backtrace: Backtrace },
    #[error2(display("标准输入只能用于一种凭据"))]
    DuplicateStdin { backtrace: Backtrace },
    #[error2(display("创建本地认证文件失败：{source}"))]
    SessionFile { source: SessionError },
    #[error2(display("输入完成标记和代理就绪文件必须使用不同路径"))]
    NotificationConflict { backtrace: Backtrace },
    #[error2(display("无法创建临时代理启动标记：{source}"))]
    ReadyFile {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("本地代理会话已撤销"))]
    Revoked { backtrace: Backtrace },
    #[error2(display("未找到绝对路径的个人主目录"))]
    Home { backtrace: Backtrace },
    #[error2(display("个人代理目录不可用：{source}"))]
    Directory { source: PartialError },
    #[error2(display("残片清理失败：{source}"))]
    Clear { source: PartialError },
    #[error2(display("仍有 {value} 个归档残片正在使用"))]
    Busy { value: usize, backtrace: Backtrace },
    #[error2(display("无法无交互读取 GHCR 凭据，已停止"))]
    NonInteractive { source: CredentialError },
    #[error2(display("读取凭据不可用，请解锁系统凭据库或运行 nixcache auth login"))]
    Credentials { source: CredentialError },
    #[error2(display("GHCR 只读令牌格式无效"))]
    Token { backtrace: Backtrace },
    #[error2(display("--github-token-stdin 必须使用管道输入"))]
    Terminal { backtrace: Backtrace },
    #[error2(display("无法从终端读取令牌（{source}）"))]
    Prompt { source: TerminalError },
    #[error2(display("读取凭据失败"))]
    ReadSecret {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("本地代理会话撤销失败：{source}"))]
    Revoke {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("系统凭据未能删除，请检查凭据库"))]
    DeleteSecret { source: CredentialError },
    #[error2(display("已写入 GHCR 读取凭据，但无法回读核实"))]
    VerifySaved { source: CredentialError },
    #[error2(display("已写入 GHCR 读取凭据，但回读内容不一致"))]
    ReadBack { backtrace: Backtrace },
    #[error2(display("构建会话文件或套接字操作失败：{source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("构建会话超时"))]
    Timeout {
        source: Elapsed,
        backtrace: Backtrace,
    },
    #[error2(display("系统时间早于 Unix 纪元"))]
    Clock {
        source: SystemTimeError,
        backtrace: Backtrace,
    },
    #[error2(display("构建任务未正常结束：{source}"))]
    Join {
        source: JoinError,
        backtrace: Backtrace,
    },
    #[error2(display("响应不是 UTF-8 文本：{source}"))]
    Encoding {
        source: Utf8Error,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Json { source: JsonError },
    #[error2(display("构建会话 JSON 编码失败"))]
    Encode {
        source: EncodeError,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Core { source: CoreError },
    #[error2(display("{source}"))]
    Input { source: TypeError },
    #[error2(display("{source}"))]
    Project { source: Box<BuilderError> },

    #[error2(display("{source}"))]
    Index { source: ProxyIndexError },

    #[error2(display("{source}"))]
    Cli { source: CliError },

    #[error2(display("{source}"))]
    Oci { source: OciError },

    #[error2(display("Failed to initialize upstream cache client: {source}"))]
    Upstream {
        source: reqwest::Error,
        backtrace: Backtrace,
    },

    #[error2(display("TCP socket bind error: {source}"))]
    Bind {
        source: io::Error,
        backtrace: Backtrace,
    },

    #[error2(display("Socket address resolution error: {source}"))]
    AddrParse {
        source: AddrParseError,
        backtrace: Backtrace,
    },

    #[error2(display("Axum HTTP server execution error: {source}"))]
    Server {
        source: io::Error,
        backtrace: Backtrace,
    },
}

impl ProxyError {
    /// 数据校验失败使用 EX_DATAERR，供临时登录区别于可重试的凭据或网络故障。
    /// `None` 表示不是正常退出的 Nix 构建失败，调用方按故障类型处理。
    pub(crate) fn build_exit(&self) -> Option<i32> {
        if let Self::Build {
            source: BuildError::NixBuild { status, .. },
            ..
        } = self
        {
            status.code()
        } else {
            None
        }
    }
    pub fn is_integrity_error(&self) -> bool {
        match self {
            Self::Index { source, .. } => source.is_integrity(),
            Self::Multiple {
                value: failures, ..
            } => failures.0.iter().any(Self::is_integrity_error),
            Self::Build { .. }
            | Self::Logout { .. }
            | Self::RelativePartialDir { .. }
            | Self::MissingDiskSettings { .. }
            | Self::UnexpectedDiskSettings { .. }
            | Self::PersonalAddress { .. }
            | Self::DuplicateStdin { .. }
            | Self::SessionFile { .. }
            | Self::ReadyFile { .. }
            | Self::NotificationConflict { .. }
            | Self::Revoked { .. }
            | Self::Home { .. }
            | Self::Directory { .. }
            | Self::Clear { .. }
            | Self::Busy { .. }
            | Self::NonInteractive { .. }
            | Self::Credentials { .. }
            | Self::Token { .. }
            | Self::Terminal { .. }
            | Self::ReadSecret { .. }
            | Self::Prompt { .. }
            | Self::Revoke { .. }
            | Self::DeleteSecret { .. }
            | Self::VerifySaved { .. }
            | Self::ReadBack { .. }
            | Self::Io { .. }
            | Self::Timeout { .. }
            | Self::Clock { .. }
            | Self::Join { .. }
            | Self::Encoding { .. }
            | Self::InvalidStatus { .. }
            | Self::StatusTooLarge { .. }
            | Self::Json { .. }
            | Self::Encode { .. }
            | Self::Core { .. }
            | Self::Input { .. }
            | Self::Project { .. }
            | Self::Cli { .. }
            | Self::Oci { .. }
            | Self::Upstream { .. }
            | Self::Bind { .. }
            | Self::AddrParse { .. }
            | Self::Server { .. } => false,
        }
    }
}
