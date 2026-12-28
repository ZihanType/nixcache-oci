//! 失败诊断只投影固定的操作、错误变体和安全字段。错误的 Display、Debug 及远端正文
//! 都可能包含上传地址或凭据。仅在受保护的诊断文件中附上经核验的 Store 路径样本。
use std::{
    io,
    mem::take,
    sync::{Arc, Mutex},
};

use nixcache_core::{CoreError, validate_store_path};
use nixcache_ghcr::{
    ContentDigest, OciClient, OciError, ReqwestTransport, TokenError, TransportError,
    client::{ReadFailure, ReadRetry},
};
use reqwest::StatusCode;
use serde::Serialize;

use super::{exporter::ExportPhase, official::LookupError};
use crate::{BuilderError, CompressionError, NixExecError};

// 导出阶段决定可收录的本地错误说明。字段名调整不能改变脱敏范围。
#[derive(Default, Clone, Copy)]
pub(super) enum Step {
    #[default]
    Export,
    Upload,
    Verify,
    Manifest,
}

#[derive(Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Cause {
    stage: &'static str,
    chain: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_attempt: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    io_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual: Option<String>,
}

impl Cause {
    // 同一阶段的名称供错误分组、加密诊断及逐项路径保留策略共用。
    const EVIDENCE: &str = "evidence";
    const REUSE: &str = "reuse";

    pub(crate) fn evidence(variant: &'static str) -> Self {
        Self::new(Self::EVIDENCE, variant)
    }

    pub(crate) fn evidence_error(error: &BuilderError) -> Self {
        Self::project(Self::EVIDENCE, error)
    }

    pub(crate) fn reuse(variant: &'static str) -> Self {
        Self::new(Self::REUSE, variant)
    }

    fn keep_paths(&self) -> bool {
        matches!(self.stage, Self::EVIDENCE | Self::REUSE)
    }

    // 同类错误保留首个样本的预期值和实测值，计数不按样本值拆分。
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

    fn retry(stage: &'static str, retry: ReadRetry) -> Self {
        let mut cause = match retry.reason {
            ReadFailure::Http(status) => Self {
                stage,
                ..Self::default()
            }
            .http("HttpStatus", status),
            ReadFailure::Timeout => Self::new(stage, "TransportError::Timeout"),
            ReadFailure::ConnectionFailed(kind) => {
                Self::new(stage, "TransportError::ConnectionFailed").io(&kind.into())
            }
        };
        cause.operation = Some(retry.operation);
        cause.read_attempt = Some(retry.attempt);
        cause.retry_ms = Some(retry.delay.as_millis());
        cause
    }

    pub(crate) fn new(stage: &'static str, variant: &'static str) -> Self {
        Self {
            stage,
            chain: vec![variant],
            ..Self::default()
        }
    }

    pub(crate) fn queue_full(queue: &'static str) -> Self {
        Self {
            operation: Some(queue),
            ..Self::new("queue", "TrySendError::Full")
        }
    }

    pub(crate) fn official(error: LookupError) -> Self {
        use LookupError::*;
        let cause = Self::evidence("unproven");
        let variant = match error {
            Http(status) => return cause.http("HttpStatus", status.as_u16()),
            Origin => "officialOrigin",
            Timeout => "officialTimeout",
            Transport => "officialTransport",
            TooLarge => "officialTooLarge",
            Metadata => "officialMetadata",
            Hash => "officialHashMismatch",
            Signature => "officialInvalidSignature",
        };
        cause.inner(variant)
    }

    fn inner(mut self, variant: &'static str) -> Self {
        self.chain.push(variant);
        self
    }

    pub(crate) fn context(mut self, variant: &'static str) -> Self {
        self.chain.insert(0, variant);
        self
    }

    fn http(mut self, variant: &'static str, status: u16) -> Self {
        self.http_status = Some(status);
        self.detail = StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .map(str::to_owned);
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
        let mut cause = Self::project("pathInfo", error);
        if let BuilderError::Nix(NixExecError::ExitFailure { stderr, .. }) = error
            && let Some(path) = sample(path)
        {
            cause.detail = [
                format!("error: getting status of \"{path}\": No such file or directory"),
                format!("error: getting status of \"{path}\": Permission denied"),
                format!("error: path '{path}' is not valid"),
            ]
            .into_iter()
            .find(|known| stderr.lines().any(|line| line == known));
        }
        cause
    }

    fn io(mut self, error: &io::Error) -> Self {
        // 流式读取把 OCI 错误嵌在 io::Error 内，不能只报告 Other。
        if let Some(source) = error.get_ref().and_then(|e| e.downcast_ref::<OciError>()) {
            return self.oci(source);
        }
        self.io_kind = Some(format!("{:?}", error.kind()));
        self
    }

    pub(super) fn export(step: Step, error: &BuilderError) -> Self {
        let stage = match step {
            Step::Export => "export",
            Step::Upload => "archiveUpload",
            Step::Verify => "archiveVerify",
            Step::Manifest => "pathManifest",
        };
        let mut cause = Self::project(stage, error);
        // zstd 在完成摘要校验前就可能拒绝损坏的帧，只返回 io::ErrorKind::Other。
        // 与 libzstd 的 ZSTD_getErrorName 固定短语精确匹配，排除传输层包装的动态错误。
        if let (Step::Verify, BuilderError::Io(error)) = (step, error)
            && !error
                .get_ref()
                .is_some_and(|source| source.is::<OciError>())
        {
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

    pub(crate) fn project(stage: &'static str, error: &BuilderError) -> Self {
        use BuilderError::*;
        let cause = |variant| Self::new(stage, variant);
        match error {
            Oci(e) => cause("BuilderError::Oci").oci(e),
            Io(e) => cause("BuilderError::Io").io(e),
            Core(e) => cause("BuilderError::Core").core(e),
            Nix(e) => {
                let mut source = cause("BuilderError::Nix");
                match e {
                    NixExecError::Process(e) => source.inner("NixExecError::Process").io(e),
                    NixExecError::ExitFailure { status, .. } => {
                        source.exit_code = status.code();
                        source.inner("NixExecError::ExitFailure")
                    }
                    NixExecError::Execution(_) => source.inner("NixExecError::Execution"),
                }
            }
            Compression(e) => {
                let CompressionError::Zstd(error) = e;
                cause("BuilderError::Compression")
                    .inner("CompressionError::Zstd")
                    .io(error)
            }
            NarInfo(_) => cause("BuilderError::NarInfo"),
            Json(_) => cause("BuilderError::Json"),
            Join(_) => cause("BuilderError::Join"),
            Signing(_) => cause("BuilderError::Signing"),
            _ => cause("BuilderError"),
        }
    }

    fn core(mut self, error: &CoreError) -> Self {
        use CoreError::*;
        let kind = match error {
            InvalidIndex { details } => {
                self.detail = safe_detail(details).map(str::to_owned);
                "CoreError::InvalidIndex"
            }
            InvalidEntry { .. } => "CoreError::InvalidEntry",
            InvalidReceipt { .. } => "CoreError::InvalidReceipt",
            ReceiptOriginMismatch { .. } => "CoreError::ReceiptOriginMismatch",
            Type(_) => "CoreError::Type",
            NarInfoParse(_) => "CoreError::NarInfoParse",
            _ => "CoreError",
        };
        self.inner(kind)
    }

    pub(crate) fn oci(mut self, error: &OciError) -> Self {
        use OciError::*;
        let kind = match error {
            BlobCheckFailed(s) => return self.http("OciError::BlobCheckFailed", s.as_u16()),
            BlobDownloadFailed(s) => return self.http("OciError::BlobDownloadFailed", s.as_u16()),
            BlobUploadFailed(s) => return self.http("OciError::BlobUploadFailed", s.as_u16()),
            ManifestFetchFailed(s) => {
                return self.http("OciError::ManifestFetchFailed", s.as_u16());
            }
            ManifestPushFailed(s) => return self.http("OciError::ManifestPushFailed", s.as_u16()),
            AuthenticationFailed { status, .. } => {
                return self.http("OciError::AuthenticationFailed", status.as_u16());
            }
            Token(e) => {
                self = self.inner("OciError::Token");
                match e {
                    TokenError::ExchangeFailed { status, .. } => {
                        return self.http("TokenError::ExchangeFailed", status.as_u16());
                    }
                    TokenError::FlightFailed => "TokenError::FlightFailed",
                    TokenError::InvalidResponse { .. } => "TokenError::InvalidResponse",
                    TokenError::TokenMissingInBody => "TokenError::TokenMissingInBody",
                }
            }
            Transport(e) => {
                self = self.inner("OciError::Transport");
                match e {
                    TransportError::HttpStatus { status, .. } => {
                        return self.http("TransportError::HttpStatus", status.as_u16());
                    }
                    TransportError::Io(e) => return self.inner("TransportError::Io").io(e),
                    TransportError::ConnectionFailed { source, .. } => {
                        return self.inner("TransportError::ConnectionFailed").io(source);
                    }
                    TransportError::Timeout { .. } => "TransportError::Timeout",
                    TransportError::InvalidUri { .. } => "TransportError::InvalidUri",
                    TransportError::HeaderParse { .. } => "TransportError::HeaderParse",
                    TransportError::ResponseTooLarge { .. } => "TransportError::ResponseTooLarge",
                    TransportError::RequestBudgetExhausted => {
                        "TransportError::RequestBudgetExhausted"
                    }
                }
            }
            AuthChallengeInvalid { .. } => "OciError::AuthChallengeInvalid",
            AuthenticationNotReplayable { .. } => "OciError::AuthenticationNotReplayable",
            InsufficientPermission { .. } => "OciError::InsufficientPermission",
            BlobNotFound { .. } => "OciError::BlobNotFound",
            DigestMismatch {
                expected, actual, ..
            } => {
                self.expected = digest(expected);
                self.actual = digest(actual);
                "OciError::DigestMismatch"
            }
            HeaderDigestMismatch {
                expected, header, ..
            } => {
                self.expected = digest(expected);
                self.actual = digest(header);
                "OciError::HeaderDigestMismatch"
            }
            SizeLimitExceeded { limit, actual, .. } => {
                self.expected = Some(limit.to_string());
                self.actual = Some(actual.to_string());
                "OciError::SizeLimitExceeded"
            }
            SizeMismatch {
                expected, actual, ..
            } => {
                self.expected = Some(expected.to_string());
                self.actual = Some(actual.to_string());
                "OciError::SizeMismatch"
            }
            InvalidDescriptor { details, .. } => {
                self.detail = safe_detail(details).map(str::to_owned);
                "OciError::InvalidDescriptor"
            }
            UploadDigestUnavailable => "OciError::UploadDigestUnavailable",
            UploadLocationMissing => "OciError::UploadLocationMissing",
            InvalidUtf8Manifest(_) => "OciError::InvalidUtf8Manifest",
            Core(e) => return self.inner("OciError::Core").core(e),
            Json(_) => "OciError::Json",
            Io(e) => return self.inner("OciError::Io").io(e),
            _ => "OciError",
        };
        self.inner(kind)
    }
}

// 同一错误变体覆盖多处检查。只匹配本地固定短语，永不回显输入字符串或动态拼接的 details。
fn safe_detail(details: &str) -> Option<&'static str> {
    [
        "缺少指定生产快照，请核实访问权限和包状态",
        "归档解压后超长",
        "归档原始内容与签名元数据不符",
        "归档响应不完整",
        "归档压缩大小不匹配",
        "缺少压缩大小",
        "缺少路径清单身份",
        "路径、归档或 Nix 签名不符",
        "路径与归档的绑定签名不符",
        "索引与路径清单摘要不符",
        "路径清单标签无效",
        "路径清单标签不规范",
        "清单与标签路径或归档不匹配",
        "路径清单格式错误",
        "路径清单必须有唯一归档层",
        "缺少路径清单注解",
        "缺少 narinfo",
        "缺少独立绑定签名",
        "narinfo 格式错误",
        "路径格式错误",
        "路径绑定签名无效",
        "无法回读新路径清单",
        "写入的路径清单与回读结果不符",
        "现有路径清单不符，禁止覆盖",
    ]
    .into_iter()
    .find(|&safe| safe == details)
}

fn digest(value: &str) -> Option<String> {
    ContentDigest::parse(value)
        .ok()
        .map(|digest| digest.to_string())
}

// Nix Store 名称不超过 211 字节。只允许名称字符，不能借此写入 URL 或任意输出。
fn sample(path: &str) -> Option<String> {
    validate_store_path(path).ok()?;
    let (_, name) = path.split_once('-')?;
    (name.len() <= 211
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c)))
    .then(|| path.to_owned())
}

#[derive(Serialize)]
pub(crate) struct Group {
    phase: &'static str,
    attempt: usize,
    decision: &'static str,
    #[serde(flatten)]
    cause: Cause,
    count: usize,
    sample: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    paths: Vec<String>,
}

// 按观察顺序记录失败尝试，取证失败另保留每项路径。观察器不参与判定或重试。
#[derive(Default)]
pub(crate) struct Failures(Mutex<Vec<Group>>);

impl Failures {
    // 每次导出拥有自己的路径、阶段和次数，内部读取重试不增加导出次数。
    pub(crate) fn observe(
        self: &Arc<Self>,
        client: &OciClient<ReqwestTransport>,
        stage: &'static str,
        phase: ExportPhase,
        attempt: usize,
        path: &str,
    ) -> OciClient<ReqwestTransport> {
        let failures = self.clone();
        let path = path.to_owned();
        client.observe_read_retries(move |retry| {
            failures.record(phase, attempt, "retry", Cause::retry(stage, retry), &path);
        })
    }

    pub(crate) fn record(
        &self,
        phase: ExportPhase,
        attempt: usize,
        decision: &'static str,
        cause: Cause,
        path: &str,
    ) {
        let phase = match phase {
            ExportPhase::Background => "background",
            ExportPhase::Final => "reconcile",
        };
        let Ok(mut rows) = self.0.lock() else { return };
        // 拒发平台回执时没有完整回执可供对照。为每种取证失败保留全部已核实路径，
        // 仍按相同原因分组计数，单项大小等附加字段仅代表首个样本。
        let keep_paths = cause.keep_paths();
        if let Some(row) = rows.iter_mut().find(|row| {
            row.phase == phase
                && row.attempt == attempt
                && row.decision == decision
                && row.cause.same_group(&cause)
        }) {
            row.count += 1;
            if keep_paths {
                row.paths.extend(sample(path));
            }
        } else {
            let sample = sample(path);
            rows.push(Group {
                phase,
                attempt,
                decision,
                cause,
                count: 1,
                paths: sample.iter().filter(|_| keep_paths).cloned().collect(),
                sample,
            });
        }
    }

    pub(crate) fn drain(&self) -> Vec<Group> {
        self.0
            .lock()
            .map(|mut rows| take(&mut *rows))
            .unwrap_or_default()
    }
}
