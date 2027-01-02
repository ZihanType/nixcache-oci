//! 计划字节只在这里转为可供验收和历史观测使用的只读输入。
use std::collections::BTreeMap;

use error2::prelude::*;
use nixcache_core::{BuildRound, RunAttempt, RunId, SnapshotId, SystemArch, json::from_slice};
use nixcache_ghcr::ContentDigest;
use serde_json::to_vec;
use zeroize::Zeroizing;

use super::{PlanDraft, Result, selection};
use crate::{artifact::Run, snapshot::SnapshotFields, workflow::workflow_error};

pub(super) enum PlanUse {
    Recovery,
    Snapshot,
}

/// 只从同一份计划原文取得摘要、已接收来源和验收输入，不能单独替换运行身份。
#[must_use]
pub(crate) struct SnapshotInput {
    fields: SnapshotFields,
    publisher: RunAttempt,
    sources: BTreeMap<SystemArch, (RunAttempt, ContentDigest)>,
}

impl SnapshotInput {
    pub(crate) fn fields(&self) -> &SnapshotFields {
        &self.fields
    }

    pub(crate) fn into_fields(self) -> SnapshotFields {
        self.fields
    }

    pub(crate) fn publisher(&self) -> RunAttempt {
        self.publisher
    }

    pub(crate) fn sources(&self) -> &BTreeMap<SystemArch, (RunAttempt, ContentDigest)> {
        &self.sources
    }
}

/// 冻结和读取都在取得原文时绑定摘要，调用方不能另行提供一份草稿或摘要。
#[must_use]
pub(super) struct PlanDocument {
    draft: PlanDraft,
    digest: SnapshotId,
}

impl PlanDocument {
    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(Self {
            draft: from_slice(bytes).context(workflow_error::Decode2)?,
            digest: SnapshotId::from_bytes(bytes),
        })
    }

    pub(super) fn encode(draft: PlanDraft) -> Result<(Self, Zeroizing<Vec<u8>>)> {
        let bytes = Zeroizing::new(to_vec(&draft).context(workflow_error::Encode2)?);
        let digest = SnapshotId::from_bytes(&bytes);
        Ok((Self { draft, digest }, bytes))
    }

    pub(super) fn bind(
        self,
        session: &Run<'_>,
        round: BuildRound,
        run: RunId,
        attempt: RunAttempt,
        purpose: PlanUse,
    ) -> Result<SnapshotInput> {
        let Self { draft, digest } = self;
        if matches!(purpose, PlanUse::Recovery) {
            let (expected, selected) = selection(session.inputs, round).attach()?;
            if expected != draft.expected || selected != draft.selection {
                return workflow_error::PlanIdentity2.fail();
            }
        }
        let key = session
            .inputs
            .public_key()
            .context(workflow_error::Cli2)?
            .to_owned();
        let origin = &draft.round;
        if origin.attempt != round
            || origin.run != run
            || BuildRound::from(draft.publisher) < round
            || draft.publisher > attempt
            || session.target.as_ref() != Some(&origin.repo)
            || draft.source_ref.as_deref().is_some_and(|v| {
                v.trim().is_empty() || v.trim() != v || v.contains(char::is_control)
            })
        {
            return workflow_error::SnapshotOrigin2.fail();
        }
        origin
            .check_sources(
                &draft.expected,
                &draft.selection,
                &key,
                draft.prepared.created(),
            )
            .attach()?;
        let round = draft.round;
        let sources = round
            .receipts
            .iter()
            .map(|(system, f)| (*system, (f.attempt, f.digest.clone())))
            .collect();
        Ok(SnapshotInput {
            publisher: draft.publisher,
            sources,
            fields: SnapshotFields {
                key,
                prepared: draft.prepared,
                level: draft.level,
                expires_at: draft.expires_at,
                official: draft.official,
                run,
                repo: round.repo,
                attempt: round.attempt,
                expected: draft.expected.len(),
                failed: !round.rejected.is_empty(),
                submissions: round.receipts.into_values().map(|f| f.submission).collect(),
                snapshot_digest: digest,
            },
        })
    }
}
