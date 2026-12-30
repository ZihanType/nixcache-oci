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
use nixcache_core::SystemArch;
use nixcache_core::{CoreError, NarInfoParseError, TypeError, json::JsonError};
use nixcache_ghcr::OciError;
use serde::{Deserialize, Serialize};
use serde_json::Error as EncodeError;
use std::{collections::BTreeMap, error::Error as StdError, fmt, io};
use strum::EnumDiscriminants;
use thiserror::Error;
use time::error::ComponentRange;

/// 持久化诊断保留发生点及全部来源。只在加密记录中读写。
#[must_use]
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>")]
pub(crate) struct Causes(Vec<String>);

#[derive(Debug, Error)]
pub(crate) enum CauseError {
    #[error("缺少诊断原因")]
    Empty,
    #[error("第 {0} 条诊断原因为空白")]
    Blank(usize),
}

impl TryFrom<Vec<String>> for Causes {
    type Error = CauseError;

    fn try_from(messages: Vec<String>) -> Result<Self, Self::Error> {
        if messages.is_empty() {
            return Err(CauseError::Empty);
        }
        if let Some(index) = messages
            .iter()
            .position(|message| message.trim().is_empty())
        {
            return Err(CauseError::Blank(index.saturating_add(1)));
        }
        Ok(Self(messages))
    }
}

impl Causes {
    pub(crate) fn capture(error: &dyn StdError) -> Self {
        let mut messages = Vec::new();
        let mut next = Some(error);
        while let Some(source) = next {
            let message = source.to_string();
            messages.push(if message.trim().is_empty() {
                "错误未提供文本".into()
            } else {
                message
            });
            next = source.source();
        }
        Self(messages)
    }
}

impl fmt::Display for Causes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("，原因是 "))
    }
}

#[derive(Debug, Error, EnumDiscriminants)]
#[strum_discriminants(name(Failure), derive(Serialize, Deserialize))]
pub enum WorkflowError {
    #[error("验收或修复统计溢出")]
    StatisticsOverflow,
    #[error(transparent)]
    NarInfo(#[from] NarInfoParseError),
    #[error(transparent)]
    Archives(#[from] Evidence),
    #[error("归档核对失败 {evidence}，恢复失败 {source}")]
    ArchiveRecovery {
        evidence: Evidence,
        source: Box<WorkflowError>,
    },
    #[error(transparent)]
    Recovery(#[from] RecoveryFailures),
    #[error("普通验收故障不能用于修复")]
    NotRepairable,
    #[error("{failure}，保存加密诊断失败 {source}")]
    DiagnosticWrite {
        failure: Box<Self>,
        source: ArtifactError,
    },
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Builder(#[from] BuilderError),
    #[error(transparent)]
    Cli(#[from] CliError),
    #[error(transparent)]
    Oci(#[from] OciError),
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error(transparent)]
    Decode(#[from] JsonError),
    #[error(transparent)]
    Encode(#[from] EncodeError),
    #[error(transparent)]
    Time(#[from] ComponentRange),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Value(#[from] TypeError),
    #[error(transparent)]
    Official(#[from] reqwest::Error),
    #[error("缺少预期平台")]
    MissingPlatforms,
    #[error("无效或重复平台")]
    DuplicatePlatform,
    #[error("缺少回执来源")]
    MissingSources,
    #[error("缺少有效回执来源")]
    SourceSelection,
    #[error(transparent)]
    Receipt(#[from] ReceiptFailure),
    #[error("缺少压缩大小")]
    MissingSize,
    #[error("缺少输入文件")]
    MissingInput,
    #[error("构建输入为空")]
    EmptyInput,
    #[error("生产内容与回执冲突")]
    PublicationConflict,
    #[error("缺少探针")]
    MissingProbe,
    #[error("验收探针重复")]
    DuplicateProbe,
    #[error("缺少官方证明")]
    OfficialProof,
    #[error("本轮缺少有效新回执，保留原快照 {0:?}")]
    NoReceipts(BTreeMap<SystemArch, Rejection>),
    #[error("缺少当前尝试")]
    NoAttempt,
    #[error("发布环境或构建轮次不符")]
    Environment,
    #[error("发布计划与本次运行不符")]
    PlanIdentity,
    #[error("提交失败 {commit}，回查原生产清单失败 {source}")]
    CommitAndRead {
        commit: Box<BuilderError>,
        source: Box<WorkflowError>,
    },
    #[error("无法确认原清单已提交，禁止重新发布")]
    UnconfirmedCommit,
    #[error("原清单内容不符")]
    CommitContent,
    #[error("验收窗口已过期")]
    Window,
    #[error("轮次、来源或平台不符")]
    SnapshotOrigin,
    #[error("回执摘要或选择范围不符")]
    ReceiptDigest,
    #[error("缺少验收探针")]
    VerificationProbe,
    #[error("原提交缺少私有路径")]
    MissingPrivate,
    #[error("选定归档超出捕获范围")]
    Scope,
    #[error("官方归档范围不符")]
    OfficialScope,
    #[error("官方归档身份或签名不符")]
    OfficialSignature,
    #[error("诊断与快照不符")]
    SnapshotIdentity,
    #[error("验收空间估计溢出")]
    SpaceOverflow,
    #[error("原生产快照路径已隔离或选定归档不符")]
    PublishedEntry,
    #[error("缺少路径清单")]
    MissingPathManifest,
    #[error("诊断来源不符")]
    DiagnosticOrigin,
    #[error("诊断归档与原快照不符")]
    DiagnosticScope,
    #[error("原快照缺少路径")]
    MissingPath,
    #[error("原始故障依据不符")]
    FaultIdentity,
    #[error("生产索引已变更，拒绝继续修复")]
    ProductionChanged,
    #[error(transparent)]
    Uncertain(#[from] RepairFailures),
    #[error("官方来源不可用")]
    OfficialOrigin,
    #[error(transparent)]
    OfficialArchive(#[from] LookupFailures),
    #[error("缺少原始归档")]
    MissingArchive,
    #[error("冻结验收代理中断")]
    Interrupted,
}
