//! 失败诊断只投影固定的操作、错误变体和安全字段。错误的 Display、Debug 及远端正文
//! 都可能包含上传地址或凭据。受保护的诊断逐项保留已核验的路径和实测值。
use std::{
    io,
    mem::take,
    sync::{Arc, Mutex},
};

use nixcache_core::{CoreError, StorePath};
use nixcache_ghcr::{
    OciClient, OciError, ReqwestTransport, TokenError, TransportError,
    client::{ReadFailure, ReadOperation, ReadRetry},
};
use reqwest::StatusCode;
use serde::{Serialize, Serializer};

use super::{exporter::ExportPhase, official::LookupError};
use crate::{BuilderError, CompressionError, NixExecError, diagnostic, server::ServerCause};
#[derive(Serialize, PartialEq, Eq, Copy, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Stage {
    #[default]
    Export,
    ArchiveUpload,
    ArchiveVerify,
    ArchiveRead,
    IndexRefresh,
    ReadHealth,
    Evidence,
    Reuse,
    PathInfo,
    PathManifest,
    ValidateProbe,
    Receipt,
    Validate,
    Queue,
    RegistryRead,
}
#[derive(Serialize, PartialEq, Eq, Copy, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Decision {
    Fallback,
    Failed,
    Defer,
    Reject,
    Retry,
    Exhausted,
}
#[derive(Serialize, PartialEq, Eq)]
#[serde(untagged)]
enum Operation {
    Queue(ServerCause),
    Request(ReadOperation),
}
#[derive(Serialize, PartialEq, Eq, Copy, Clone)]
pub(crate) enum Code {
    #[serde(rename = "BuilderError::Archive")]
    BuilderArchive,
    #[serde(rename = "BuilderError::Artifact")]
    BuilderArtifact,
    #[serde(rename = "BuilderError::Cli")]
    BuilderCli,
    #[serde(rename = "BuilderError::Compression")]
    BuilderCompression,
    #[serde(rename = "BuilderError::Core")]
    BuilderCore,
    #[serde(rename = "BuilderError::Export")]
    BuilderExport,
    #[serde(rename = "BuilderError::Flake")]
    BuilderFlake,
    #[serde(rename = "BuilderError::InitPackageInternal")]
    BuilderInitPackageInternal,
    #[serde(rename = "BuilderError::InitPackagePublic")]
    BuilderInitPackagePublic,
    #[serde(rename = "BuilderError::InitVisibilityUnavailable")]
    BuilderInitVisibilityUnavailable,
    #[serde(rename = "BuilderError::Initialization")]
    BuilderInitialization,
    #[serde(rename = "BuilderError::Inventory")]
    BuilderInventory,
    #[serde(rename = "BuilderError::Io")]
    BuilderIo,
    #[serde(rename = "BuilderError::Join")]
    BuilderJoin,
    #[serde(rename = "BuilderError::Json")]
    BuilderJson,
    #[serde(rename = "BuilderError::Metrics")]
    BuilderMetrics,
    #[serde(rename = "BuilderError::Nix")]
    BuilderNix,
    #[serde(rename = "BuilderError::Oci")]
    BuilderOci,
    #[serde(rename = "BuilderError::Production")]
    BuilderProduction,
    #[serde(rename = "BuilderError::Rebuild")]
    BuilderRebuild,
    #[serde(rename = "BuilderError::Receipt")]
    BuilderReceipt,
    #[serde(rename = "BuilderError::Report")]
    BuilderReport,
    #[serde(rename = "BuilderError::Retention")]
    BuilderRetention,
    #[serde(rename = "BuilderError::Credentials")]
    BuilderCredentials,
    #[serde(rename = "BuilderError::Signing")]
    BuilderSigning,
    #[serde(rename = "BuilderError::Verification")]
    BuilderVerification,
    #[serde(rename = "CompressionError::LengthOverflow")]
    CompressionLengthOverflow,
    #[serde(rename = "CompressionError::Zstd")]
    CompressionZstd,
    #[serde(rename = "CoreError::InvalidLedger")]
    CoreInvalidLedger,
    #[serde(rename = "CoreError::InvalidEntry")]
    CoreInvalidEntry,
    #[serde(rename = "CoreError::InvalidIndex")]
    CoreInvalidIndex,
    #[serde(rename = "CoreError::InvalidReceipt")]
    CoreInvalidReceipt,
    #[serde(rename = "CoreError::InvalidShard")]
    CoreInvalidShard,
    #[serde(rename = "CoreError::InvalidShardSet")]
    CoreInvalidShardSet,
    #[serde(rename = "CoreError::LimitExceeded")]
    CoreLimitExceeded,
    #[serde(rename = "CoreError::NarInfoParse")]
    CoreNarInfoParse,
    #[serde(rename = "CoreError::ReceiptOriginMismatch")]
    CoreReceiptOriginMismatch,
    #[serde(rename = "CoreError::Type")]
    CoreType,
    #[serde(rename = "CoreError::Validation")]
    CoreValidation,
    #[serde(rename = "HttpStatus")]
    HttpStatus,
    #[serde(rename = "NixExecError::ConflictingMetadata")]
    NixExecConflictingMetadata,
    #[serde(rename = "NixExecError::ConflictingPath")]
    NixExecConflictingPath,
    #[serde(rename = "NixExecError::ExitFailure")]
    NixExecExitFailure,
    #[serde(rename = "NixExecError::InvalidHash")]
    NixExecInvalidHash,
    #[serde(rename = "NixExecError::MissingDumpStdout")]
    NixExecMissingDumpStdout,
    #[serde(rename = "NixExecError::MissingMetadata")]
    NixExecMissingMetadata,
    #[serde(rename = "NixExecError::MissingPath")]
    NixExecMissingPath,
    #[serde(rename = "NixExecError::MissingSize")]
    NixExecMissingSize,
    #[serde(rename = "NixExecError::Path")]
    NixExecPath,
    #[serde(rename = "NixExecError::Process")]
    NixExecProcess,
    #[serde(rename = "OciError::AuthChallengeInvalid")]
    OciAuthChallengeInvalid,
    #[serde(rename = "OciError::AuthenticationFailed")]
    OciAuthenticationFailed,
    #[serde(rename = "OciError::AuthenticationNotReplayable")]
    OciAuthenticationNotReplayable,
    #[serde(rename = "OciError::BlobCheckFailed")]
    OciBlobCheckFailed,
    #[serde(rename = "OciError::BlobDownloadFailed")]
    OciBlobDownloadFailed,
    #[serde(rename = "OciError::BlobNotFound")]
    OciBlobNotFound,
    #[serde(rename = "OciError::BlobUploadFailed")]
    OciBlobUploadFailed,
    #[serde(rename = "OciError::Compression")]
    OciCompression,
    #[serde(rename = "OciError::Core")]
    OciCore,
    #[serde(rename = "OciError::PackageRequest")]
    OciPackageRequest,
    #[serde(rename = "OciError::DeletionVerificationFailed")]
    OciDeletionVerificationFailed,
    #[serde(rename = "OciError::DigestMismatch")]
    OciDigestMismatch,
    #[serde(rename = "OciError::InvalidDigestHeader")]
    OciInvalidDigestHeader,
    #[serde(rename = "OciError::HeaderDigestMismatch")]
    OciHeaderDigestMismatch,
    #[serde(rename = "OciError::IndexNotVisible")]
    OciIndexNotVisible,
    #[serde(rename = "OciError::InvalidDescriptor")]
    OciInvalidDescriptor,
    #[serde(rename = "OciError::InvalidEndpoint")]
    OciInvalidEndpoint,
    #[serde(rename = "OciError::InvalidRegistry")]
    OciInvalidRegistry,
    #[serde(rename = "OciError::InvalidRepository")]
    OciInvalidRepository,
    #[serde(rename = "OciError::InvalidUtf8Manifest")]
    OciInvalidUtf8Manifest,
    #[serde(rename = "OciError::Io")]
    OciIo,
    #[serde(rename = "OciError::Json")]
    OciJson,
    #[serde(rename = "OciError::ManifestFetchFailed")]
    OciManifestFetchFailed,
    #[serde(rename = "OciError::ManifestPushFailed")]
    OciManifestPushFailed,
    #[serde(rename = "OciError::PackageUnverified")]
    OciPackageUnverified,
    #[serde(rename = "OciError::PaginationFailed")]
    OciPaginationFailed,
    #[serde(rename = "OciError::SizeLimitExceeded")]
    OciSizeLimitExceeded,
    #[serde(rename = "OciError::SizeMismatch")]
    OciSizeMismatch,
    #[serde(rename = "OciError::Token")]
    OciToken,
    #[serde(rename = "OciError::Transport")]
    OciTransport,
    #[serde(rename = "OciError::UnsupportedMediaType")]
    OciUnsupportedMediaType,
    #[serde(rename = "OciError::UploadDigestUnavailable")]
    OciUploadDigestUnavailable,
    #[serde(rename = "OciError::UploadLocation")]
    OciUploadLocation,
    #[serde(rename = "TokenError::ExchangeFailed")]
    TokenExchangeFailed,
    #[serde(rename = "TokenError::FlightFailed")]
    TokenFlightFailed,
    #[serde(rename = "TokenError::InvalidResponse")]
    TokenInvalidResponse,
    #[serde(rename = "TokenError::TokenMissingInBody")]
    TokenTokenMissingInBody,
    #[serde(rename = "TransportError::ConnectionFailed")]
    TransportConnectionFailed,
    #[serde(rename = "TransportError::ContentLength")]
    TransportContentLength,
    #[serde(rename = "TransportError::HttpStatus")]
    TransportHttpStatus,
    #[serde(rename = "TransportError::InvalidUri")]
    TransportInvalidUri,
    #[serde(rename = "TransportError::Io")]
    TransportIo,
    #[serde(rename = "TransportError::RequestBudgetExhausted")]
    TransportRequestBudgetExhausted,
    #[serde(rename = "TransportError::LengthOverflow")]
    TransportLengthOverflow,
    #[serde(rename = "TransportError::ResponseTooLarge")]
    TransportResponseTooLarge,
    #[serde(rename = "TransportError::Timeout")]
    TransportTimeout,
    #[serde(rename = "TrySendError::Full")]
    TrySendFull,
    #[serde(rename = "officialHashMismatch")]
    OfficialHashMismatch,
    #[serde(rename = "officialInvalidSignature")]
    OfficialInvalidSignature,
    #[serde(rename = "officialMetadata")]
    OfficialMetadata,
    #[serde(rename = "officialOrigin")]
    OfficialOrigin,
    #[serde(rename = "officialTimeout")]
    OfficialTimeout,
    #[serde(rename = "officialTooLarge")]
    OfficialTooLarge,
    #[serde(rename = "officialTransport")]
    OfficialTransport,
    #[serde(rename = "unproven")]
    Unproven,

    #[serde(untagged)]
    Server(ServerCause),
}
impl From<ServerCause> for Code {
    fn from(value: ServerCause) -> Self {
        Self::Server(value)
    }
}

// 导出阶段决定可收录的本地错误说明。字段名调整不能改变脱敏范围。
#[derive(Default, Clone, Copy)]
pub(super) enum Step {
    #[default]
    Export,
    Upload,
    Verify,
    Manifest,
}

#[derive(PartialEq, Eq)]
struct IoKind(io::ErrorKind);

impl Serialize for IoKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:?}", self.0))
    }
}

#[derive(Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Cause {
    #[serde(skip)]
    trace: Option<String>,
    stage: Stage,
    chain: Vec<Code>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<Operation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_attempt: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    io_kind: Option<IoKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual: Option<String>,
}

impl Cause {
    pub(crate) fn evidence(variant: impl Into<Code>) -> Self {
        Self::new(Stage::Evidence, variant)
    }

    pub(crate) fn reuse(variant: impl Into<Code>) -> Self {
        Self::new(Stage::Reuse, variant)
    }

    fn same_group(&self, other: &Self) -> bool {
        self.stage == other.stage
            && self.chain == other.chain
            && self.operation == other.operation
            && self.read_attempt == other.read_attempt
            && self.retry_ms == other.retry_ms
            && self.http_status == other.http_status
            && self.io_kind == other.io_kind
            && self.detail == other.detail
            && self.exit_code == other.exit_code
    }

    fn retry(stage: Stage, retry: ReadRetry) -> Self {
        let mut cause = match retry.reason {
            ReadFailure::Http(status) => Self {
                stage,
                ..Self::default()
            }
            .http(Code::HttpStatus, status),
            ReadFailure::Timeout(kind) => {
                Self::new(stage, Code::TransportTimeout).with_io_kind(kind)
            }
            ReadFailure::ConnectionFailed(kind) => {
                Self::new(stage, Code::TransportConnectionFailed).with_io_kind(kind)
            }
        };
        cause.trace = Some(retry.trace.into_string());
        cause.operation = Some(Operation::Request(retry.operation));
        cause.read_attempt = Some(retry.attempt);
        cause.retry_ms = Some(retry.delay.as_millis());
        cause
    }

    pub(crate) fn new(stage: Stage, variant: impl Into<Code>) -> Self {
        Self {
            stage,
            chain: vec![variant.into()],
            ..Self::default()
        }
    }

    pub(crate) fn queue_full(queue: ServerCause) -> Self {
        Self {
            operation: Some(Operation::Queue(queue)),
            ..Self::new(Stage::Queue, Code::TrySendFull)
        }
    }

    pub(crate) fn official(error: &LookupError) -> Self {
        use LookupError::*;
        let mut cause = Self::evidence(Code::Unproven);
        cause.trace = Some(diagnostic::render(error));
        let variant = match error {
            Http { status, .. } => return cause.http(Code::HttpStatus, *status),
            ClientInit { .. } => ServerCause::OfficialClient.into(),
            Origin { .. } => Code::OfficialOrigin,
            Timeout { .. } => Code::OfficialTimeout,
            Transport { .. } => Code::OfficialTransport,
            TooLarge { .. } => Code::OfficialTooLarge,
            Encoding { .. } | Parse { .. } | InvalidProof { .. } => Code::OfficialMetadata,
            Hash { .. } => Code::OfficialHashMismatch,
            Signature { .. } => Code::OfficialInvalidSignature,
        };
        cause.inner(variant)
    }

    fn inner(mut self, variant: Code) -> Self {
        self.chain.push(variant);
        self
    }

    pub(crate) fn context(mut self, variant: impl Into<Code>) -> Self {
        self.chain.insert(0, variant.into());
        self
    }

    fn http(mut self, variant: Code, status: StatusCode) -> Self {
        self.http_status = Some(status.as_u16());
        self.detail = status.canonical_reason().map(str::to_owned);
        self.inner(variant)
    }

    pub(crate) fn sizes(mut self, expected: u64, actual: u64) -> Self {
        if expected != actual {
            self.expected = Some(expected.to_string());
            self.actual = Some(actual.to_string());
        }
        self
    }

    // 只接受确实描述本轮所查路径的固定 Nix 报错，其他 stderr 行可能带有凭据。
    pub(crate) fn path_info(path: &str, error: &BuilderError) -> Self {
        let mut cause = Self::project(Stage::PathInfo, error);
        if let BuilderError::Nix {
            source: NixExecError::ExitFailure { stderr, .. },
            ..
        } = error
            && let Some(path) = sample(path)
        {
            cause.detail = [
                format!("error: getting status of \"{path}\": No such file or directory"),
                format!("error: getting status of \"{path}\": Permission denied"),
                format!("error: path '{path}' is not valid"),
            ]
            .into_iter()
            .find(|known| stderr.contains_line(known));
        }
        cause
    }

    fn io(self, error: &io::Error) -> Self {
        self.with_io_kind(Some(error.kind()))
    }

    fn with_io_kind(mut self, kind: Option<io::ErrorKind>) -> Self {
        self.io_kind = kind.map(IoKind);
        self
    }

    pub(super) fn export(step: Step, error: &BuilderError) -> Self {
        let stage = match step {
            Step::Export => Stage::Export,
            Step::Upload => Stage::ArchiveUpload,
            Step::Verify => Stage::ArchiveVerify,
            Step::Manifest => Stage::PathManifest,
        };
        let mut cause = Self::project(stage, error);
        // zstd 在完成摘要校验前就可能拒绝损坏的帧，只返回 io::ErrorKind::Other。
        // 与 libzstd 的 ZSTD_getErrorName 固定短语精确匹配。传输故障由 Oci 分支处理。
        if let (Step::Verify, BuilderError::Io { source: error, .. }) = (step, error) {
            let text = error.to_string();
            cause.detail = [
                "Unknown frame descriptor",
                "Unsupported frame parameter",
                "Frame requires too much memory for decoding",
                "Data corruption detected",
                "Restored data doesn't match checksum",
                "Dictionary mismatch",
                "Src size is incorrect",
            ]
            .into_iter()
            .find(|&known| known == text)
            .map(str::to_owned);
        }
        cause
    }

    pub(crate) fn project(stage: Stage, error: &BuilderError) -> Self {
        use BuilderError::*;
        let cause = |variant| Self {
            trace: Some(diagnostic::render(error)),
            ..Self::new(stage, variant)
        };
        match error {
            Oci { source: e, .. } => cause(Code::BuilderOci).oci(e),
            Io { source: e, .. } => cause(Code::BuilderIo).io(e),
            Core { source: e, .. } => cause(Code::BuilderCore).core(e),
            Nix { source: e, .. } => {
                let mut source = cause(Code::BuilderNix);
                match e {
                    NixExecError::Process { source: e, .. } => {
                        source.inner(Code::NixExecProcess).io(e)
                    }
                    NixExecError::ExitFailure { status, .. } => {
                        source.exit_code = status.code();
                        source.inner(Code::NixExecExitFailure)
                    }
                    NixExecError::Path { .. } => source.inner(Code::NixExecPath),
                    NixExecError::InvalidHash { .. } => source.inner(Code::NixExecInvalidHash),
                    NixExecError::MissingPath { .. } => source.inner(Code::NixExecMissingPath),
                    NixExecError::MissingSize { .. } => source.inner(Code::NixExecMissingSize),
                    NixExecError::MissingMetadata { .. } => {
                        source.inner(Code::NixExecMissingMetadata)
                    }
                    NixExecError::ConflictingPath { .. } => {
                        source.inner(Code::NixExecConflictingPath)
                    }
                    NixExecError::ConflictingMetadata { .. } => {
                        source.inner(Code::NixExecConflictingMetadata)
                    }
                    NixExecError::MissingDumpStdout { .. } => {
                        source.inner(Code::NixExecMissingDumpStdout)
                    }
                }
            }
            Compression { source: e, .. } => {
                let source = cause(Code::BuilderCompression);
                match e {
                    CompressionError::Zstd { source: error, .. } => {
                        source.inner(Code::CompressionZstd).io(error)
                    }
                    CompressionError::LengthOverflow { .. } => {
                        source.inner(Code::CompressionLengthOverflow)
                    }
                }
            }

            Json { .. } => cause(Code::BuilderJson),
            Join { .. } => cause(Code::BuilderJoin),
            Signing { .. } => cause(Code::BuilderSigning),
            Production { source: e, .. } => {
                let mut c = cause(Code::BuilderProduction);
                c.detail = Some(e.to_string());
                c
            }
            Archive { source: e, .. } => {
                use crate::validation::ArchiveError;
                let mut c = cause(Code::BuilderArchive);
                // 组名只包含类别，数值和摘要属于各路径的独立观测。
                let (detail, expected, actual) = match e {
                    ArchiveError::SizeConflict {
                        expected, actual, ..
                    } => ("归档压缩大小不匹配", expected, actual),
                    ArchiveError::Oversized {
                        expected, actual, ..
                    } => ("归档解压后超长", expected, actual),
                    ArchiveError::NarMismatch {
                        expected_size,
                        actual_size,
                        ..
                    } => ("归档原始内容与签名元数据不符", expected_size, actual_size),
                    ArchiveError::MissingSize { .. }
                    | ArchiveError::Overflow { .. }
                    | ArchiveError::Decode { .. }
                    | ArchiveError::ContentConflict { .. }
                    | ArchiveError::SharedMetadata { .. }
                    | ArchiveError::ClosureTooLarge { .. }
                    | ArchiveError::MissingProbe { .. }
                    | ArchiveError::SharedTooLarge { .. }
                    | ArchiveError::Truncated { .. }
                    | ArchiveError::DownloadOverflow { .. } => {
                        c.detail = Some(e.to_string());
                        return c;
                    }
                };
                c.detail = Some(detail.to_owned());
                c.sizes(*expected, *actual)
            }
            Receipt { .. } => cause(Code::BuilderReceipt),
            Retention { .. } => cause(Code::BuilderRetention),
            Initialization { .. } => cause(Code::BuilderInitialization),
            Rebuild { .. } => cause(Code::BuilderRebuild),
            Verification { .. } => cause(Code::BuilderVerification),
            Export { .. } => cause(Code::BuilderExport),
            Artifact { .. } => cause(Code::BuilderArtifact),
            Inventory { .. } => cause(Code::BuilderInventory),
            Report { .. } => cause(Code::BuilderReport),
            Metrics { .. } => cause(Code::BuilderMetrics),
            Flake { .. } => cause(Code::BuilderFlake),
            Credentials { .. } => cause(Code::BuilderCredentials),
            Cli { .. } => cause(Code::BuilderCli),
            InitPackagePublic { .. } => cause(Code::BuilderInitPackagePublic),
            InitPackageInternal { .. } => cause(Code::BuilderInitPackageInternal),
            InitVisibilityUnavailable { .. } => cause(Code::BuilderInitVisibilityUnavailable),
        }
    }

    fn core(mut self, error: &CoreError) -> Self {
        use CoreError::*;
        let kind = match error {
            InvalidIndex {
                source: details, ..
            } => {
                self.detail = Some(details.to_string());
                Code::CoreInvalidIndex
            }
            InvalidEntry { .. } => Code::CoreInvalidEntry,
            InvalidReceipt { .. } => Code::CoreInvalidReceipt,
            ReceiptOriginMismatch { .. } => Code::CoreReceiptOriginMismatch,
            Type { .. } => Code::CoreType,
            NarInfoParse { .. } => Code::CoreNarInfoParse,
            Validation { source: errors, .. } => {
                self.detail = Some(errors.to_string());
                Code::CoreValidation
            }
            InvalidShard { .. } => Code::CoreInvalidShard,
            InvalidShardSet { .. } => Code::CoreInvalidShardSet,
            InvalidLedger { .. } => Code::CoreInvalidLedger,
            LimitExceeded { .. } => Code::CoreLimitExceeded,
        };
        self.inner(kind)
    }

    pub(crate) fn oci(mut self, error: &OciError) -> Self {
        use OciError::*;
        self.trace.get_or_insert_with(|| diagnostic::render(error));
        let kind = match error {
            BlobCheckFailed { status: s, .. } => {
                return self.http(Code::OciBlobCheckFailed, *s);
            }
            BlobDownloadFailed { status: s, .. } => {
                return self.http(Code::OciBlobDownloadFailed, *s);
            }
            BlobUploadFailed { status: s, .. } => {
                return self.http(Code::OciBlobUploadFailed, *s);
            }
            ManifestFetchFailed { status: s, .. } => {
                return self.http(Code::OciManifestFetchFailed, *s);
            }
            ManifestPushFailed { status: s, .. } => {
                return self.http(Code::OciManifestPushFailed, *s);
            }
            AuthenticationFailed { status, .. } => {
                return self.http(Code::OciAuthenticationFailed, *status);
            }
            Token { source: e, .. } => {
                self = self.inner(Code::OciToken);
                match e {
                    TokenError::ExchangeFailed { status, .. } => {
                        return self.http(Code::TokenExchangeFailed, *status);
                    }
                    TokenError::FlightTimeout { kind, .. } => {
                        return self.with_io_kind(*kind).inner(Code::TransportTimeout);
                    }
                    TokenError::FlightConnection { kind, .. } => {
                        return self
                            .with_io_kind(*kind)
                            .inner(Code::TransportConnectionFailed);
                    }
                    TokenError::FlightIo { kind, .. } => {
                        return self.with_io_kind(Some(*kind)).inner(Code::TransportIo);
                    }
                    TokenError::FlightFailed { .. } => Code::TokenFlightFailed,
                    TokenError::InvalidResponse { .. } => Code::TokenInvalidResponse,
                    TokenError::TokenMissingInBody { .. } => Code::TokenTokenMissingInBody,
                }
            }
            Transport { source: e, .. } => {
                self = self.inner(Code::OciTransport).with_io_kind(e.io_kind());
                match e {
                    TransportError::HttpStatus { status, .. }
                    | TransportError::RequestStatus { status, .. } => {
                        return self.http(Code::TransportHttpStatus, *status);
                    }
                    TransportError::Io { .. } => Code::TransportIo,
                    TransportError::ConnectionFailed { .. } => Code::TransportConnectionFailed,
                    TransportError::Timeout { .. } => Code::TransportTimeout,
                    TransportError::InvalidUri { .. } => Code::TransportInvalidUri,
                    TransportError::ContentLength { source, .. } => {
                        self.detail = Some(source.to_string());
                        Code::TransportContentLength
                    }
                    TransportError::LengthOverflow { .. } => Code::TransportLengthOverflow,
                    TransportError::ResponseTooLarge { .. } => Code::TransportResponseTooLarge,
                    TransportError::RequestBudgetExhausted { .. } => {
                        Code::TransportRequestBudgetExhausted
                    }
                }
            }
            AuthChallengeInvalid { .. } => Code::OciAuthChallengeInvalid,
            AuthenticationNotReplayable { .. } => Code::OciAuthenticationNotReplayable,
            BlobNotFound { .. } => Code::OciBlobNotFound,
            DigestMismatch {
                expected, actual, ..
            } => {
                self.expected = Some(expected.to_string());
                self.actual = Some(actual.to_string());
                Code::OciDigestMismatch
            }
            InvalidDigestHeader { source, .. } => {
                self.detail = Some(source.to_string());
                Code::OciInvalidDigestHeader
            }
            HeaderDigestMismatch {
                expected, header, ..
            } => {
                self.expected = Some(expected.to_string());
                self.actual = Some(header.to_string());
                Code::OciHeaderDigestMismatch
            }
            SizeLimitExceeded { limit, actual, .. } => {
                self.expected = Some(limit.to_string());
                self.actual = Some(actual.to_string());
                Code::OciSizeLimitExceeded
            }
            SizeMismatch {
                expected, actual, ..
            } => {
                self.expected = Some(expected.to_string());
                self.actual = Some(actual.to_string());
                Code::OciSizeMismatch
            }
            InvalidDescriptor {
                source: details, ..
            } => {
                self.detail = Some(details.to_string());
                Code::OciInvalidDescriptor
            }
            UploadDigestUnavailable { .. } => Code::OciUploadDigestUnavailable,
            UploadLocation { .. } => Code::OciUploadLocation,
            InvalidUtf8Manifest { .. } => Code::OciInvalidUtf8Manifest,
            Core { source: e, .. } => return self.inner(Code::OciCore).core(e),
            Json { .. } => Code::OciJson,
            Io { source: e, .. } => return self.inner(Code::OciIo).io(e),
            InvalidEndpoint { .. } => Code::OciInvalidEndpoint,
            PackageRequest {
                source: failure, ..
            } => {
                self.detail = Some(failure.operation().to_string());
                return self.http(Code::OciPackageRequest, failure.status());
            }
            PackageUnverified { .. } => Code::OciPackageUnverified,
            UnsupportedMediaType { .. } => Code::OciUnsupportedMediaType,
            Compression { .. } => Code::OciCompression,
            DeletionVerificationFailed { .. } => Code::OciDeletionVerificationFailed,
            PaginationFailed { .. } => Code::OciPaginationFailed,
            IndexNotVisible { .. } => Code::OciIndexNotVisible,
            InvalidRegistry { .. } => Code::OciInvalidRegistry,
            InvalidRepository { .. } => Code::OciInvalidRepository,
        };
        self.inner(kind)
    }
}

// Nix Store 名称不超过 211 字节。只允许名称字符，不能借此写入 URL 或任意输出。
/// `None` 表示无法提取安全的路径样本，原始故障仍单独保留。
fn sample(path: &str) -> Option<String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "诊断只保留有效的 Store 路径样本，其他文本可能含有秘密，原错误另行记录"
    )]
    let sample = StorePath::parse(path).ok()?;
    Some(sample.to_string())
}

#[derive(Serialize)]
struct Observation {
    trace: String,
    path: Option<String>,
    expected: Option<String>,
    actual: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Group {
    phase: ExportPhase,
    attempt: usize,
    decision: Decision,
    #[serde(flatten)]
    cause: Cause,
    count: usize,
    sample: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
    observations: Vec<Observation>,
}

// 按观察顺序记录失败尝试，取证失败另保留每项路径。观察器不参与判定或重试。
#[derive(Default)]
pub(crate) struct Failures(Mutex<Vec<Group>>);

impl Failures {
    // 每次导出拥有自己的路径、阶段和次数，内部读取重试不增加导出次数。
    pub(crate) fn observe(
        self: &Arc<Self>,
        client: &OciClient<ReqwestTransport>,
        stage: Stage,
        phase: ExportPhase,
        attempt: usize,
        path: &str,
    ) -> OciClient<ReqwestTransport> {
        client.observe_read_retries(self.observer(stage, phase, attempt, path))
    }

    pub(crate) fn observer(
        self: &Arc<Self>,
        stage: Stage,
        phase: ExportPhase,
        attempt: usize,
        path: &str,
    ) -> impl Fn(ReadRetry) + Send + Sync + Clone + 'static + use<> {
        let failures = self.clone();
        let path = path.to_owned();
        move |retry| {
            failures.record(
                phase,
                attempt,
                Decision::Retry,
                Cause::retry(stage, retry),
                &path,
            );
        }
    }

    #[track_caller]
    pub(crate) fn record(
        &self,
        phase: ExportPhase,
        attempt: usize,
        decision: Decision,
        mut cause: Cause,
        path: &str,
    ) {
        let mut rows = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let sample = sample(path);
        // 队列已满等直接观察到的状态没有底层错误对象，保留作出判断的位置。
        use std::panic::Location;
        let site = Location::caller();
        let observation = Observation {
            trace: cause.trace.take().unwrap_or_else(|| site.to_string()),
            path: sample.clone(),
            expected: cause.expected.clone(),
            actual: cause.actual.clone(),
        };
        if let Some(row) = rows.iter_mut().find(|row| {
            row.phase == phase
                && row.attempt == attempt
                && row.decision == decision
                && row.cause.same_group(&cause)
        }) {
            row.paths.extend(sample);
            row.observations.push(observation);
            row.count = row.observations.len();
        } else {
            rows.push(Group {
                phase,
                attempt,
                decision,
                cause,
                count: 1,
                observations: vec![observation],
                paths: sample.iter().cloned().collect(),
                sample,
            });
        }
    }

    pub(crate) fn drain(&self) -> Vec<Group> {
        take(&mut *self.0.lock().unwrap_or_else(|error| error.into_inner()))
    }
}

#[cfg(test)]
mod tests {
    use error2::prelude::*;

    use super::*;
    use crate::error::builder_error;

    #[test]
    fn connection_retry_carries_only_observed_io_kinds() {
        use std::{io::ErrorKind, time::Duration};

        let retry = |kind| {
            Cause::retry(
                Stage::ArchiveRead,
                ReadRetry {
                    operation: ReadOperation::StreamBlob,
                    attempt: 1,
                    delay: Duration::from_millis(250),
                    reason: ReadFailure::ConnectionFailed(kind),
                    trace: "connection".into(),
                },
            )
        };
        let reset = retry(Some(ErrorKind::ConnectionReset));
        assert!(matches!(
            reset.io_kind,
            Some(IoKind(ErrorKind::ConnectionReset))
        ));
        assert!(matches!(
            reset.chain.as_slice(),
            [Code::TransportConnectionFailed]
        ));
        let unknown = retry(None);
        assert!(unknown.io_kind.is_none());
        assert!(!reset.same_group(&unknown));
    }

    #[test]
    fn grouping_retains_every_path_and_size_pair() {
        let failures = Failures::default();
        for i in 1u64..=2 {
            let path = format!("/nix/store/{}-candidate-{i}", "0".repeat(32));
            use crate::validation::archive_error;
            let error = if i == 1 {
                archive_error::SizeConflict2 {
                    expected: i,
                    actual: i.checked_add(1).unwrap(),
                }
                .build()
            } else {
                let conflict = archive_error::SizeConflict2 {
                    expected: i,
                    actual: i.checked_add(1).unwrap(),
                };
                conflict.build()
            };
            let cause = Cause::project(Stage::Evidence, &error.context(builder_error::Archive2));
            failures.record(ExportPhase::Final, 1, Decision::Reject, cause, &path);
        }
        let rows = failures.drain();
        assert_eq!(rows.len(), 1);
        let group = &rows[0];
        assert_eq!(group.count, 2);
        assert_eq!(group.observations.len(), 2);
        let first = &group.observations[0].trace;
        let second = &group.observations[1].trace;
        assert_ne!(first, second);
        assert!(first.contains("src/nix/diagnostic.rs:"));
        for (index, item) in group.observations.iter().enumerate() {
            assert_eq!(item.path.as_ref(), group.paths.get(index));
            assert_eq!(
                item.expected,
                Some((index.checked_add(1).unwrap()).to_string())
            );
            assert_eq!(
                item.actual,
                Some((index.checked_add(2).unwrap()).to_string())
            );
        }
    }
}
