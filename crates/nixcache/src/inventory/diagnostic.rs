//! 盘点失败逐项写入加密附件，公开摘要只保留固定原因。
use nixcache_ghcr::{OciError, TransportError};
use serde::{Serialize, Serializer};

use crate::BuilderError;
use std::fmt::{self, Display, Formatter};

#[derive(Clone, Copy, Debug, strum::Display, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reason {
    #[strum(to_string = "扫描期间索引或包版本变化")]
    Changed,
    #[strum(to_string = "无法复核生产索引或包版本首页")]
    Recheck,
    #[strum(to_string = "已达到统计读取预算")]
    Budget,
    #[strum(to_string = "同一摘要的大小声明不一致")]
    Conflict,
    #[strum(to_string = "对象保存大小无法核实")]
    Unverified,
    #[strum(to_string = "对象不存在")]
    Absent,
    #[strum(to_string = "元数据读取或校验失败")]
    Invalid,
    #[strum(to_string = "生产快照不可读")]
    Snapshot,
    #[strum(to_string = "包版本未完整枚举")]
    Enumeration,
    #[strum(to_string = "达到包版本统计上限")]
    Limit,
    #[strum(to_string = "清单不可读")]
    Unreadable,
}

impl Serialize for Reason {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Operation {
    Consistency,
    Budget,
    Size,
    #[serde(rename = "HEAD")]
    Head,
    Manifest,
    Inventory,
    Versions,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Production,
    History,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Stage {
    Response,
    Redirect,
    Transport,
    Digest,
    SizeLimit,
    Validation,
}

#[derive(Debug, Serialize)]
pub struct Failure {
    phase: Phase,
    pub(super) reason: Reason,
    operation: Operation,
    reference: String,
    current: bool,
    stage: Stage,
    status: Option<u16>,
    attempts: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual: Option<String>,
    // 原始错误含任意外部文本，留给本地调用方，不直接序列化。
    #[serde(skip)]
    pub source: Option<Box<BuilderError>>,
}

// 公开错误只列每个失败的固定原因。对象身份和上游细节保留在加密报告内。
impl Display for Failure {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reason)
    }
}

impl Failure {
    pub(super) fn new(
        reason: Reason,
        operation: Operation,
        reference: &str,
        current: bool,
        source: Option<BuilderError>,
    ) -> Self {
        let mut failure = Self {
            reason,
            operation,
            reference: reference.into(),
            current,
            phase: if current {
                Phase::Production
            } else {
                Phase::History
            },
            stage: Stage::Validation,
            status: None,
            attempts: None,
            expected: None,
            actual: None,
            source: None,
        };
        if let Some(BuilderError::Oci { source: e, .. }) = &source {
            failure.describe(e);
        }
        failure.source = source.map(Box::new);
        failure
    }

    pub(super) fn difference(mut self, expected: String, actual: String) -> Self {
        self.expected = Some(expected);
        self.actual = Some(actual);
        self
    }

    fn response(&mut self, status: u16, attempts: u8) {
        self.stage = Stage::Response;
        self.status = Some(status);
        self.attempts = Some(attempts);
    }

    fn describe(&mut self, error: &OciError) {
        use OciError::*;
        match error {
            Transport { source: e, .. } => match e {
                TransportError::RequestBudgetExhausted { .. } => {
                    self.reason = Reason::Budget;
                    self.operation = Operation::Budget;
                    self.stage = Stage::Transport;
                }
                TransportError::HttpStatus { status, .. }
                | TransportError::RequestStatus { status, .. } => self.response(status.as_u16(), 3),
                TransportError::InvalidUri { .. } => self.stage = Stage::Redirect,
                TransportError::Io { .. }
                | TransportError::ConnectionFailed { .. }
                | TransportError::Timeout { .. }
                | TransportError::LengthOverflow { .. }
                | TransportError::ContentLength { .. }
                | TransportError::ResponseTooLarge { .. } => self.stage = Stage::Transport,
            },
            BlobCheckFailed { status: s, .. }
            | BlobDownloadFailed { status: s, .. }
            | ManifestFetchFailed { status: s, .. }
            | BlobUploadFailed { status: s, .. }
            | ManifestPushFailed { status: s, .. }
            | AuthenticationFailed { status: s, .. } => self.response(s.as_u16(), 1),
            PackageRequest {
                source: failure, ..
            } => self.response(failure.status().as_u16(), 1),
            BlobNotFound { .. } => self.response(404, 1),
            InvalidDigestHeader { .. } => self.stage = Stage::Digest,
            DigestMismatch {
                expected, actual, ..
            }
            | HeaderDigestMismatch {
                expected,
                header: actual,
                ..
            } => {
                self.stage = Stage::Digest;
                self.expected = Some(expected.to_string());
                self.actual = Some(actual.to_string());
            }
            SizeLimitExceeded {
                limit: expected,
                actual,
                ..
            }
            | SizeMismatch {
                expected, actual, ..
            } => {
                self.stage = Stage::SizeLimit;
                self.expected = Some(expected.to_string());
                self.actual = Some(actual.to_string());
            }
            InvalidEndpoint { .. }
            | InvalidDescriptor { .. }
            | AuthChallengeInvalid { .. }
            | AuthenticationNotReplayable { .. }
            | DeletionVerificationFailed { .. }
            | PaginationFailed { .. }
            | InvalidRegistry { .. }
            | InvalidRepository { .. }
            | PackageUnverified { .. }
            | IndexNotVisible { .. }
            | UploadDigestUnavailable { .. }
            | UploadLocation { .. }
            | UnsupportedMediaType { .. }
            | InvalidUtf8Manifest { .. }
            | Token { .. }
            | Compression { .. }
            | Core { .. }
            | Json { .. }
            | Io { .. } => self.stage = Stage::Validation,
        }
    }
}

impl std::error::Error for Reason {}
