//! 发布与复验共享同一份经过认证的计划和校验错误。
use crate::round::{ReceiptFailure, Rejection};
use crate::{
    BuilderError,
    artifact::ArtifactError,
    options::CliError,
    snapshot::{
        Evidence, RepairFailures,
        cache::{LookupFailures, RecoveryFailures},
    },
};
use crate::{diagnostic, report::ReportError};
use error2::prelude::*;
use nixcache_core::SystemArch;
use nixcache_core::{CoreError, NarInfoParseError, TypeError, json::JsonError};
use nixcache_ghcr::OciError;
use serde::{Deserialize, Serialize};
use serde_json::Error as EncodeError;
use std::{collections::BTreeMap, fmt, io};

use time::error::ComponentRange;

/// 持久化诊断保留发生点及全部来源。只在加密记录中读写。
#[must_use]
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>")]
pub(crate) struct Causes(Vec<String>);

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub(crate) enum CauseError {
    #[error2(display("缺少诊断原因"))]
    Empty { backtrace: Backtrace },
    #[error2(display("第 {value} 条诊断原因为空白"))]
    Blank { value: usize, backtrace: Backtrace },
}

impl TryFrom<Vec<String>> for Causes {
    type Error = CauseError;

    fn try_from(messages: Vec<String>) -> Result<Self, Self::Error> {
        if messages.is_empty() {
            return cause_error::Empty2.fail();
        }
        if let Some(index) = messages
            .iter()
            .position(|message| message.trim().is_empty())
        {
            return cause_error::Blank2 {
                value: index.saturating_add(1),
            }
            .fail();
        }
        Ok(Self(messages))
    }
}

impl Causes {
    pub(crate) fn capture(error: &(impl Error2 + 'static)) -> Self {
        Self(diagnostic::messages(error))
    }
}

impl fmt::Display for Causes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("，原因是 "))
    }
}

/// 持久分类由协议定义。新增运行时错误时必须明确指定它对应的类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Failure {
    Report,
    Github,
    StatisticsOverflow,
    NarInfo,
    Archives,
    ArchiveRecovery,
    Recovery,
    NotRepairable,
    DiagnosticWrite,
    Io,
    Builder,
    Cli,
    Oci,
    Artifact,
    Decode,
    Encode,
    Time,
    Core,
    Value,
    Official,
    MissingPlatforms,
    DuplicatePlatform,
    MissingSources,
    SourceSelection,
    Receipt,
    MissingSize,
    MissingInput,
    EmptyInput,
    PublicationConflict,
    MissingProbe,
    DuplicateProbe,
    OfficialProof,
    NoReceipts,
    NoAttempt,
    Environment,
    PlanIdentity,
    CommitAndRead,
    UnconfirmedCommit,
    CommitContent,
    Window,
    SnapshotOrigin,
    ReceiptDigest,
    VerificationProbe,
    MissingPrivate,
    Scope,
    OfficialScope,
    OfficialSignature,
    SnapshotIdentity,
    SpaceOverflow,
    InsufficientSpace,
    PublishedEntry,
    MissingPathManifest,
    DiagnosticOrigin,
    DiagnosticScope,
    MissingPath,
    FaultIdentity,
    ProductionChanged,
    Uncertain,
    OfficialOrigin,
    OfficialArchive,
    MissingArchive,
    Interrupted,
}
impl Failure {
    pub(crate) fn classify(error: &WorkflowError) -> Self {
        match error {
            WorkflowError::Report { .. } => Self::Report,
            WorkflowError::Github { .. } => Self::Github,
            WorkflowError::StatisticsOverflow { .. } => Self::StatisticsOverflow,
            WorkflowError::NarInfo { .. } => Self::NarInfo,
            WorkflowError::Archives { .. } => Self::Archives,
            WorkflowError::ArchiveRecovery { .. } => Self::ArchiveRecovery,
            WorkflowError::Recovery { .. } => Self::Recovery,
            WorkflowError::NotRepairable { .. } => Self::NotRepairable,
            WorkflowError::DiagnosticWrite { .. } => Self::DiagnosticWrite,
            WorkflowError::Io { .. } => Self::Io,
            WorkflowError::Builder { .. } => Self::Builder,
            WorkflowError::Cli { .. } => Self::Cli,
            WorkflowError::Oci { .. } => Self::Oci,
            WorkflowError::Artifact { .. } => Self::Artifact,
            WorkflowError::Decode { .. } => Self::Decode,
            WorkflowError::Encode { .. } => Self::Encode,
            WorkflowError::Time { .. } => Self::Time,
            WorkflowError::Core { .. } => Self::Core,
            WorkflowError::Value { .. } => Self::Value,
            WorkflowError::Official { .. } => Self::Official,
            WorkflowError::MissingPlatforms { .. } => Self::MissingPlatforms,
            WorkflowError::DuplicatePlatform { .. } => Self::DuplicatePlatform,
            WorkflowError::MissingSources { .. } => Self::MissingSources,
            WorkflowError::SourceSelection { .. } => Self::SourceSelection,
            WorkflowError::Receipt { .. } => Self::Receipt,
            WorkflowError::MissingSize { .. } => Self::MissingSize,
            WorkflowError::MissingInput { .. } => Self::MissingInput,
            WorkflowError::EmptyInput { .. } => Self::EmptyInput,
            WorkflowError::PublicationConflict { .. } => Self::PublicationConflict,
            WorkflowError::MissingProbe { .. } => Self::MissingProbe,
            WorkflowError::DuplicateProbe { .. } => Self::DuplicateProbe,
            WorkflowError::OfficialProof { .. } => Self::OfficialProof,
            WorkflowError::NoReceipts { .. } => Self::NoReceipts,
            WorkflowError::NoAttempt { .. } => Self::NoAttempt,
            WorkflowError::Environment { .. } => Self::Environment,
            WorkflowError::PlanIdentity { .. } => Self::PlanIdentity,
            WorkflowError::CommitAndRead { .. } => Self::CommitAndRead,
            WorkflowError::UnconfirmedCommit { .. } => Self::UnconfirmedCommit,
            WorkflowError::CommitContent { .. } => Self::CommitContent,
            WorkflowError::Window { .. } => Self::Window,
            WorkflowError::SnapshotOrigin { .. } => Self::SnapshotOrigin,
            WorkflowError::ReceiptDigest { .. } => Self::ReceiptDigest,
            WorkflowError::VerificationProbe { .. } => Self::VerificationProbe,
            WorkflowError::MissingPrivate { .. } => Self::MissingPrivate,
            WorkflowError::Scope { .. } => Self::Scope,
            WorkflowError::OfficialScope { .. } => Self::OfficialScope,
            WorkflowError::OfficialSignature { .. } => Self::OfficialSignature,
            WorkflowError::SnapshotIdentity { .. } => Self::SnapshotIdentity,
            WorkflowError::SpaceOverflow { .. } => Self::SpaceOverflow,
            WorkflowError::InsufficientSpace { .. } => Self::InsufficientSpace,
            WorkflowError::PublishedEntry { .. } => Self::PublishedEntry,
            WorkflowError::MissingPathManifest { .. } => Self::MissingPathManifest,
            WorkflowError::DiagnosticOrigin { .. } => Self::DiagnosticOrigin,
            WorkflowError::DiagnosticScope { .. } => Self::DiagnosticScope,
            WorkflowError::MissingPath { .. } => Self::MissingPath,
            WorkflowError::FaultIdentity { .. } => Self::FaultIdentity,
            WorkflowError::ProductionChanged { .. } => Self::ProductionChanged,
            WorkflowError::Uncertain { .. } => Self::Uncertain,
            WorkflowError::OfficialOrigin { .. } => Self::OfficialOrigin,
            WorkflowError::OfficialArchive { .. } => Self::OfficialArchive,
            WorkflowError::MissingArchive { .. } => Self::MissingArchive,
            WorkflowError::Interrupted { .. } => Self::Interrupted,
        }
    }
}
#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum WorkflowError {
    #[error2(display("观测材料核实失败"))]
    Report { source: ReportError },
    #[error2(display("{source}"))]
    Github { source: crate::github::GithubError },
    #[error2(display("验收或修复统计溢出"))]
    StatisticsOverflow { backtrace: Backtrace },
    #[error2(display("{source}"))]
    NarInfo { source: NarInfoParseError },
    #[error2(display("{source}"))]
    Archives {
        source: Box<Evidence>,
        backtrace: Backtrace,
    },
    #[error2(display("归档核对失败 {evidence}，恢复失败 {source}"))]
    ArchiveRecovery {
        evidence: Box<Evidence>,
        source: Box<WorkflowError>,
    },
    #[error2(display("{source}"))]
    Recovery {
        source: RecoveryFailures,
        backtrace: Backtrace,
    },
    #[error2(display("普通验收故障不能用于修复"))]
    NotRepairable { backtrace: Backtrace },
    #[error2(display("{failure}，保存加密诊断失败 {source}"))]
    DiagnosticWrite {
        failure: Box<WorkflowError>,
        source: ArtifactError,
    },
    #[error2(display("{source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Builder { source: BuilderError },
    #[error2(display("{source}"))]
    Cli { source: CliError },
    #[error2(display("{source}"))]
    Oci { source: OciError },
    #[error2(display("{source}"))]
    Artifact { source: ArtifactError },
    #[error2(display("{source}"))]
    Decode { source: JsonError },
    #[error2(display("{source}"))]
    Encode {
        source: EncodeError,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Time {
        source: ComponentRange,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Core { source: CoreError },
    #[error2(display("{source}"))]
    Value { source: TypeError },
    #[error2(display("{source}"))]
    Official {
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("缺少预期平台"))]
    MissingPlatforms { backtrace: Backtrace },
    #[error2(display("无效或重复平台"))]
    DuplicatePlatform { backtrace: Backtrace },
    #[error2(display("缺少回执来源"))]
    MissingSources { backtrace: Backtrace },
    #[error2(display("缺少有效回执来源"))]
    SourceSelection { backtrace: Backtrace },
    #[error2(display("{source}"))]
    Receipt { source: ReceiptFailure },
    #[error2(display("缺少压缩大小"))]
    MissingSize { backtrace: Backtrace },
    #[error2(display("缺少输入文件"))]
    MissingInput { backtrace: Backtrace },
    #[error2(display("构建输入为空"))]
    EmptyInput { backtrace: Backtrace },
    #[error2(display("生产内容与回执冲突"))]
    PublicationConflict { backtrace: Backtrace },
    #[error2(display("缺少探针"))]
    MissingProbe { backtrace: Backtrace },
    #[error2(display("验收探针重复"))]
    DuplicateProbe { backtrace: Backtrace },
    #[error2(display("缺少官方证明"))]
    OfficialProof { backtrace: Backtrace },
    #[error2(display("本轮缺少有效新回执，保留原快照 {value:?}"))]
    NoReceipts {
        value: BTreeMap<SystemArch, Rejection>,
        backtrace: Backtrace,
    },
    #[error2(display("缺少当前尝试"))]
    NoAttempt { backtrace: Backtrace },
    #[error2(display("发布环境或构建轮次不符"))]
    Environment { backtrace: Backtrace },
    #[error2(display("发布计划与本次运行不符"))]
    PlanIdentity { backtrace: Backtrace },
    #[error2(display("提交失败 {commit}，回查原生产清单失败 {source}"))]
    CommitAndRead {
        commit: Box<BuilderError>,
        source: Box<WorkflowError>,
    },
    #[error2(display("无法确认原清单已提交，禁止重新发布"))]
    UnconfirmedCommit { backtrace: Backtrace },
    #[error2(display("原清单内容不符"))]
    CommitContent { backtrace: Backtrace },
    #[error2(display("验收窗口已过期"))]
    Window { backtrace: Backtrace },
    #[error2(display("轮次、来源或平台不符"))]
    SnapshotOrigin { backtrace: Backtrace },
    #[error2(display("回执摘要或选择范围不符"))]
    ReceiptDigest { backtrace: Backtrace },
    #[error2(display("缺少验收探针"))]
    VerificationProbe { backtrace: Backtrace },
    #[error2(display("原提交缺少私有路径"))]
    MissingPrivate { backtrace: Backtrace },
    #[error2(display("选定归档超出捕获范围"))]
    Scope { backtrace: Backtrace },
    #[error2(display("官方归档范围不符"))]
    OfficialScope { backtrace: Backtrace },
    #[error2(display("官方归档身份或签名不符"))]
    OfficialSignature { backtrace: Backtrace },
    #[error2(display("诊断与快照不符"))]
    SnapshotIdentity { backtrace: Backtrace },
    #[error2(display("验收空间估计溢出"))]
    SpaceOverflow { backtrace: Backtrace },
    #[error2(display("完整验收磁盘空间不足，需 {needed} 字节，可用 {available} 字节"))]
    InsufficientSpace {
        needed: u64,
        available: u64,
        backtrace: Backtrace,
    },
    #[error2(display("原生产快照路径已隔离或选定归档不符"))]
    PublishedEntry { backtrace: Backtrace },
    #[error2(display("缺少路径清单"))]
    MissingPathManifest { backtrace: Backtrace },
    #[error2(display("诊断来源不符"))]
    DiagnosticOrigin { backtrace: Backtrace },
    #[error2(display("诊断归档与原快照不符"))]
    DiagnosticScope { backtrace: Backtrace },
    #[error2(display("原快照缺少路径"))]
    MissingPath { backtrace: Backtrace },
    #[error2(display("原始故障依据不符"))]
    FaultIdentity { backtrace: Backtrace },
    #[error2(display("生产索引已变更，拒绝继续修复"))]
    ProductionChanged { backtrace: Backtrace },
    #[error2(display("{source}"))]
    Uncertain {
        source: RepairFailures,
        backtrace: Backtrace,
    },
    #[error2(display("官方来源不可用"))]
    OfficialOrigin { backtrace: Backtrace },
    #[error2(display("{source}"))]
    OfficialArchive {
        source: LookupFailures,
        backtrace: Backtrace,
    },
    #[error2(display("缺少原始归档"))]
    MissingArchive { backtrace: Backtrace },
    #[error2(display("冻结验收代理中断"))]
    Interrupted { backtrace: Backtrace },
}
