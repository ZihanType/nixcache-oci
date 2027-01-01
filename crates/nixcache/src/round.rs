//! 先验证各平台的独立回执，再对全部有效路径作一次不可拆分的合并。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    num::NonZeroU32,
    path::{Path, PathBuf},
    result,
};

use error2::prelude::*;
use nixcache_core::{ExpiresAt, PublicKey, diagnostic, public_warning};

use crate::{
    round::rejection::{read_error, receipt_failure},
    workflow::workflow_error,
};

mod rejection;

use clap::Subcommand;
use futures_util::{StreamExt, stream};
use nixcache_core::{
    BuildRound, Repository, RunAttempt, RunId, SnapshotId, StoreHash, SystemArch,
    json::{from_slice, from_str},
    retention::Isolation,
};
use nixcache_ghcr::{ContentDigest, OciClient, ReqwestTransport, roles::Publish};
use rejection::{BodyMismatch, ReadErrors};
pub use rejection::{ReceiptFailure, Rejection};
use serde::{Deserialize, Deserializer, Serialize, de::Error as DeError};
use serde_json::to_vec;
use time::UtcDateTime;
use zeroize::Zeroizing;

use crate::{
    artifact::{ArtifactError, Purpose, ReceiptView, Run, open_receipt, open_round, seal_round},
    cli::ReadArgs,
    init::check_scheduling,
    inputs::{Inputs, in_actions},
    nix::{exporter::ExportedStorePath, official},
    production::{Prepared, Production, commit_plan, isolated},
    receipt::{Submission, check_content, content},
    registry::Access,
    report::{Basis, Scope},
    snapshot::{Level, Snapshot, SnapshotInput, cache::official_archives, history},
    workflow::WorkflowError,
};

type Result<T> = result::Result<T, WorkflowError>;
type Registry = OciClient<ReqwestTransport>;
// 核实归档只取默认 16 路 OCI 缓冲读取预算的一半，预留同量余地给并发读取与核对。
pub(crate) const VERIFY_CONCURRENCY: usize = 8;

#[derive(Debug, Subcommand)]
pub enum Publication {
    /// 在不可变层全部就绪后生成加密计划，不切换生产入口
    Prepare {
        #[arg(long)]
        receipts_dir: PathBuf,
        #[arg(long)]
        round: BuildRound,
        #[arg(long)]
        level: Level,
        #[arg(long)]
        snapshot_ttl_hours: NonZeroU32,
        #[command(flatten)]
        target: ReadArgs,
    },
    /// 只在本次准备计划的尝试提交
    Commit {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: BuildRound,
        #[command(flatten)]
        target: ReadArgs,
    },
    /// 按原生产清单摘要只读核实提交，补齐发布记录
    Recover {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: BuildRound,
        #[command(flatten)]
        target: ReadArgs,
    },
}

/// 逐字节保留平台提供的正文。用于业务判断的回执只从该正文解析一次。
#[must_use]
#[derive(Serialize, Deserialize)]
#[serde(try_from = "ReceiptWire")]
pub(crate) struct FrozenReceipt {
    attempt: RunAttempt,
    body: String,
    digest: ContentDigest,
    #[serde(skip)]
    submission: Submission,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptWire {
    attempt: RunAttempt,
    body: String,
    digest: ContentDigest,
}

impl FrozenReceipt {
    pub(crate) fn from_artifact(view: ReceiptView<'_>) -> result::Result<Self, ArtifactError> {
        let (body, submission) = view.into_parts().attach()?;
        Ok(Self::freeze(body, submission))
    }

    fn parse(attempt: RunAttempt, body: String) -> result::Result<Self, ReceiptFailure> {
        let submission: Submission = from_str(&body).context(receipt_failure::Decode2)?;
        if submission.receipt.origin.run_attempt != attempt {
            return receipt_failure::Identity2.fail();
        }
        Ok(Self::freeze(body, submission))
    }

    fn freeze(body: String, submission: Submission) -> Self {
        Self {
            attempt: submission.receipt.origin.run_attempt,
            digest: ContentDigest::from_bytes(body.as_bytes()),
            body,
            submission,
        }
    }
}

impl TryFrom<ReceiptWire> for FrozenReceipt {
    type Error = WorkflowError;

    fn try_from(wire: ReceiptWire) -> Result<Self> {
        let receipt = Self::parse(wire.attempt, wire.body).context(workflow_error::Receipt2)?;
        if receipt.digest != wire.digest {
            return workflow_error::ReceiptDigest2.fail();
        }
        Ok(receipt)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoundDraft {
    repo: Repository,
    run: RunId,
    attempt: BuildRound,
    input: String,
    receipts: BTreeMap<SystemArch, FrozenReceipt>,
    rejected: BTreeMap<SystemArch, Rejection>,
}

pub(crate) fn unique_set<'de, D: Deserializer<'de>, T: Deserialize<'de> + Ord>(
    deserializer: D,
) -> result::Result<BTreeSet<T>, D::Error> {
    let values = Vec::<T>::deserialize(deserializer)?;
    let count = values.len();
    let unique = values.into_iter().collect::<BTreeSet<_>>();
    if unique.len() != count {
        return Err(DeError::custom("集合含重复项"));
    }
    Ok(unique)
}

/// 草稿只能在本模块解码。核对分区、来源与归档后，才可用于封存或提交。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanDraft {
    round: RoundDraft,
    prepared: Prepared,
    #[serde(deserialize_with = "unique_set")]
    expected: BTreeSet<SystemArch>,
    selection: BTreeMap<SystemArch, RunAttempt>,
    source_ref: Option<String>,
    level: Level,
    expires_at: ExpiresAt,
    official: BTreeMap<StoreHash, String>,
    publisher: RunAttempt,
}

#[must_use]
pub(crate) struct Plan<'a> {
    session: &'a Run<'a>,
    snapshot: Snapshot,
    bytes: Zeroizing<Vec<u8>>,
    round: BuildRound,
}

/// 封存用途由发布流程决定。只有提交成功或按原文确认已有提交后才能封存为发布记录。
#[must_use]
pub(crate) struct Record<'a> {
    plan: &'a Plan<'a>,
    purpose: Purpose,
}

impl Record<'_> {
    pub(crate) fn session(&self) -> &Run<'_> {
        self.plan.session
    }

    pub(crate) fn round(&self) -> BuildRound {
        self.plan.round
    }

    pub(crate) fn purpose(&self) -> Purpose {
        self.purpose
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.plan.bytes
    }
}

#[must_use]
pub(crate) struct CommitPlan<'a>(&'a Plan<'a>);

impl<'a> CommitPlan<'a> {
    // 提交响应丢失时只读回查，不重放 PUT。回查失败仍保留首次提交错误。
    async fn publish(self, oci: &Access<Publish>) -> Result<Record<'a>> {
        let plan = self.0;
        match commit_plan(self, oci).await.attach() {
            Ok(()) => Ok(Record {
                plan,
                purpose: Purpose::Snapshot,
            }),
            Err(commit) => {
                diagnostic!(
                    "提交未获确认，按冻结摘要只读回查，不重放写入\n{}",
                    commit.backtrace().error_message()
                );
                plan.recover(oci).await.map_err(|error| {
                    error.context(workflow_error::CommitAndRead2 {
                        commit: Box::new(commit),
                    })
                })
            }
        }
    }

    pub(crate) fn plan(self) -> &'a Plan<'a> {
        self.0
    }
}

impl<'a> Plan<'a> {
    pub(crate) fn prepared(&self) -> &Prepared {
        self.snapshot.prepared()
    }

    pub(crate) fn key(&self) -> &PublicKey {
        self.snapshot.key()
    }

    fn record(&self) -> Record<'_> {
        Record {
            plan: self,
            purpose: Purpose::Plan,
        }
    }

    async fn recover(&self, oci: &Registry) -> Result<Record<'_>> {
        let prepared = self.prepared();
        let Some(actual) = oci
            .manifests()
            .get_with_digest(prepared.digest())
            .await
            .context(workflow_error::Oci2)?
        else {
            return workflow_error::UnconfirmedCommit2.fail();
        };
        if actual.digest() != prepared.digest() || actual.body() != prepared.body() {
            return workflow_error::CommitContent2.fail();
        }
        let published = Production::load(oci, self.key(), Some(prepared.digest()))
            .await
            .context(workflow_error::Builder2)?;
        self.snapshot.check_published(&published).attach()?;
        Ok(Record {
            plan: self,
            purpose: Purpose::Snapshot,
        })
    }

    fn open(session: &'a Run<'a>, path: &Path, round: BuildRound) -> Result<(Self, RunAttempt)> {
        let bytes =
            open_round(session, path, Purpose::Plan, round).context(workflow_error::Artifact2)?;
        let draft: PlanDraft = from_slice(&bytes).context(workflow_error::Decode2)?;
        let (expected, selected) = selection(session.inputs, round).attach()?;
        let publisher = draft.publisher;
        if expected != draft.expected || selected != draft.selection {
            return workflow_error::PlanIdentity2.fail();
        }
        let snapshot = draft
            .check(
                session,
                round,
                session.id().context(workflow_error::Artifact2)?,
                session.attempt().context(workflow_error::Artifact2)?,
                &bytes,
            )
            .attach()?;
        Ok((
            Self {
                session,
                snapshot,
                bytes,
                round,
            },
            publisher,
        ))
    }
}

/// 独立修复使用被认证的原运行与验收尝试，不能借用修复作业的身份。
pub(crate) fn restore_snapshot(
    session: &Run<'_>,
    bytes: &[u8],
    round: BuildRound,
    run: RunId,
    attempt: RunAttempt,
) -> Result<Snapshot> {
    let draft: PlanDraft = from_slice(bytes).context(workflow_error::Decode2)?;
    draft.check(session, round, run, attempt, bytes).attach()
}

impl PlanDraft {
    fn freeze<'a>(self, session: &'a Run<'a>) -> Result<Plan<'a>> {
        let bytes = Zeroizing::new(to_vec(&self).context(workflow_error::Encode2)?);
        let round = self.round.attempt;
        let snapshot = self
            .check(
                session,
                round,
                session.id().context(workflow_error::Artifact2)?,
                session.attempt().context(workflow_error::Artifact2)?,
                &bytes,
            )
            .attach()?;
        Ok(Plan {
            session,
            snapshot,
            bytes,
            round,
        })
    }

    fn check(
        self,
        session: &Run<'_>,
        round: BuildRound,
        run: RunId,
        attempt: RunAttempt,
        bytes: &[u8],
    ) -> Result<Snapshot> {
        Snapshot::try_new(
            self.into_input(session, round, run, attempt, bytes)
                .attach()?,
        )
        .attach()
    }

    fn into_input(
        self,
        session: &Run<'_>,
        round: BuildRound,
        run: RunId,
        attempt: RunAttempt,
        bytes: &[u8],
    ) -> Result<SnapshotInput> {
        let key = session
            .inputs
            .public_key()
            .context(workflow_error::Cli2)?
            .to_owned();
        let origin = &self.round;
        if origin.attempt != round
            || origin.run != run
            || BuildRound::from(self.publisher) < round
            || self.publisher > attempt
            || session.target.as_ref() != Some(&origin.repo)
            || self.source_ref.as_deref().is_some_and(|v| {
                v.trim().is_empty() || v.trim() != v || v.contains(char::is_control)
            })
        {
            return workflow_error::SnapshotOrigin2.fail();
        }
        origin
            .check_sources(
                &self.expected,
                &self.selection,
                &key,
                self.prepared.created(),
            )
            .attach()?;
        let round = self.round;
        Ok(SnapshotInput {
            key,
            prepared: self.prepared,
            level: self.level,
            expires_at: self.expires_at,
            official: self.official,
            run,
            repo: round.repo,
            attempt: round.attempt,
            expected: self.expected.len(),
            failed: !round.rejected.is_empty(),
            submissions: round.receipts.into_values().map(|f| f.submission).collect(),
            snapshot_digest: SnapshotId::from_bytes(bytes),
        })
    }
}

pub(crate) fn observation_basis(
    session: &Run<'_>,
    path: &Path,
    round: BuildRound,
) -> Result<(Scope, Basis)> {
    let bytes =
        open_round(session, path, Purpose::Snapshot, round).context(workflow_error::Artifact2)?;
    let draft: PlanDraft = from_slice(&bytes).context(workflow_error::Decode2)?;
    let publisher = draft.publisher;
    let sources = draft
        .round
        .receipts
        .iter()
        .map(|(system, f)| (*system, (f.attempt, f.digest.clone())))
        .collect();
    let input = draft
        .into_input(
            session,
            round,
            session.id().context(workflow_error::Artifact2)?,
            session.attempt().context(workflow_error::Artifact2)?,
            &bytes,
        )
        .attach()?;
    let scope = Scope::from_frozen(&input, sources);
    let basis = history(input, publisher).attach()?;
    Ok((scope, basis))
}

pub(crate) fn selection(
    ctx: &Inputs,
    round: BuildRound,
) -> Result<(BTreeSet<SystemArch>, BTreeMap<SystemArch, RunAttempt>)> {
    let systems = ctx
        .expect_systems
        .as_deref()
        .context(workflow_error::MissingPlatforms2)?;
    let mut expected = BTreeSet::new();
    for system in systems.split(',') {
        let arch = SystemArch::parse_strict(system).context(workflow_error::Value2)?;
        if arch.as_str() != system || !expected.insert(arch) {
            return workflow_error::DuplicatePlatform2.fail();
        }
    }
    let attempts: BTreeMap<SystemArch, RunAttempt> = from_str(
        ctx.receipt_attempts
            .as_deref()
            .context(workflow_error::MissingSources2)?,
    )
    .context(workflow_error::Decode2)?;
    if attempts.is_empty()
        || attempts
            .iter()
            .any(|(name, n)| !expected.contains(name) || BuildRound::from(*n) > round)
    {
        return workflow_error::SourceSelection2.fail();
    }
    Ok((expected, attempts))
}

impl RoundDraft {
    fn has_current_receipt(&self) -> bool {
        self.receipts
            .values()
            .any(|receipt| BuildRound::from(receipt.attempt) == self.attempt)
    }

    fn check_sources(
        &self,
        expected: &BTreeSet<SystemArch>,
        selected: &BTreeMap<SystemArch, RunAttempt>,
        key: &PublicKey,
        frozen_at: UtcDateTime,
    ) -> Result<()> {
        // 每个选定来源恰好对应一份有效回执或一项拒绝，未交付回执的平台只计入预期数。
        if !self.has_current_receipt()
            || self.receipts.len().checked_add(self.rejected.len()) != Some(selected.len())
            || selected.iter().any(|(system, source)| {
                !expected.contains(system)
                    || BuildRound::from(*source) > self.attempt
                    || match (self.receipts.get(system), self.rejected.get(system)) {
                        (Some(receipt), None) => receipt.attempt != *source,
                        (None, Some(Rejection::Isolated {})) => {
                            BuildRound::from(*source) == self.attempt
                        }
                        (None, Some(Rejection::Receipt { .. })) => false,
                        (Some(_), Some(_)) | (None, None) => true,
                    }
            })
        {
            return workflow_error::SourceSelection2.fail();
        }
        for (system, frozen) in &self.receipts {
            self.check_receipt(system, frozen, key, frozen_at)
                .context(workflow_error::Receipt2)?;
        }
        Ok(())
    }

    fn check_receipt(
        &self,
        system: &SystemArch,
        frozen: &FrozenReceipt,
        key: &PublicKey,
        at: UtcDateTime,
    ) -> result::Result<(), ReceiptFailure> {
        let submission = &frozen.submission;
        let receipt = &submission.receipt;
        if receipt.repo != self.repo
            || receipt.system != *system
            || submission.capture.input.as_ref() != Some(&self.input)
            || receipt.origin.run_id != self.run
            || BuildRound::from(frozen.attempt) > self.attempt
            || receipt.public_key.as_ref() != Some(key)
        {
            return receipt_failure::Identity2.fail();
        }
        if at < receipt.timestamp.utc() || at >= submission.expires_at.utc() {
            return receipt_failure::Expired2.fail();
        }
        Ok(())
    }

    async fn receive(
        &self,
        session: &Run<'_>,
        dir: &Path,
        system: &SystemArch,
        attempt: RunAttempt,
        oci: &Registry,
        production: &Production,
    ) -> result::Result<FrozenReceipt, ReceiptFailure> {
        let key = production.key();
        let path = dir.join(format!("receipt-{system}.enc"));
        let frozen = open_receipt(session, &path, *system, attempt, &self.input)
            .context(receipt_failure::Artifact2)?;
        self.check_receipt(system, &frozen, key, UtcDateTime::now())
            .attach()?;
        let private = &frozen.submission.capture.private;
        for (hash, candidate) in private {
            if oci
                .paths()
                .verify(&candidate.entry, key)
                .map_err(|error| error.context(receipt_failure::Verify2 { hash: hash.clone() }))?
                != *hash
                || (!candidate.staged && !production.entries.contains_key(hash))
            {
                return receipt_failure::Manifest2 { hash: hash.clone() }.fail();
            }
        }
        if attempt != session.attempt().context(receipt_failure::Artifact2)? {
            // 跨尝试重新核对每条路径的原始清单，按压缩摘要去重查询正文。
            let mut blobs = HashMap::new();
            for candidate in private.values() {
                let entry = &candidate.entry;
                let size = entry.narinfo_meta.file_size.ok_or_else(|| {
                    receipt_failure::MissingSize2 {
                        digest: entry.nar_digest.clone(),
                    }
                    .build()
                })?;
                if blobs
                    .insert(&entry.nar_digest, size)
                    .is_some_and(|prior| prior != size)
                {
                    return receipt_failure::SharedSize2 {
                        digest: entry.nar_digest.clone(),
                    }
                    .fail();
                }
            }
            let manifests = stream::iter(private)
                .map(|(hash, candidate)| async move {
                    match oci
                        .paths()
                        .present(
                            hash,
                            &candidate.entry.nar_digest,
                            &candidate.manifest_digest,
                            key,
                        )
                        .await
                        .attach()
                    {
                        Ok(true) => None,
                        Ok(false) => {
                            Some(read_error::MissingManifest2 { hash: hash.clone() }.build())
                        }
                        Err(error) => {
                            Some(error.context(read_error::Manifest2 { hash: hash.clone() }))
                        }
                    }
                })
                .buffer_unordered(VERIFY_CONCURRENCY)
                .collect::<Vec<_>>()
                .await;
            let bodies = stream::iter(blobs)
                .map(|(digest, expected)| async move {
                    match oci
                        .blobs()
                        .head_size(&ContentDigest::from(digest))
                        .await
                        .attach()
                    {
                        Ok(None) => Some(
                            read_error::MissingBody2 {
                                digest: digest.clone(),
                            }
                            .build(),
                        ),
                        Ok(Some(actual)) => BodyMismatch::observe(digest.clone(), expected, actual)
                            .map(|source| source.context(read_error::BodySize2)),
                        Err(error) => Some(error.context(read_error::Body2 {
                            digest: digest.clone(),
                        })),
                    }
                })
                .buffer_unordered(VERIFY_CONCURRENCY)
                .collect::<Vec<_>>()
                .await;
            let failures = manifests.into_iter().chain(bodies).flatten();
            if let Some(errors) = ReadErrors::collect(failures) {
                return Err(errors.context(receipt_failure::ReadChecks2));
            }
        }
        Ok(frozen)
    }
}

async fn prepare<'a>(
    oci: &Access<Publish>,
    session: &'a Run<'a>,
    dir: &Path,
    attempt: BuildRound,
    level: Level,
    snapshot_ttl_hours: NonZeroU32,
    key: &PublicKey,
) -> Result<Plan<'a>> {
    let (expected, selection) = selection(session.inputs, attempt).attach()?;
    let source_ref = session.inputs.source_ref().context(workflow_error::Cli2)?;
    let mut round = RoundDraft {
        run: session.id().context(workflow_error::Artifact2)?,
        repo: oci.repo().clone(),
        attempt,
        input: session
            .inputs
            .input()
            .context(workflow_error::Cli2)?
            .context(workflow_error::MissingInput2)?,
        receipts: BTreeMap::new(),
        rejected: BTreeMap::new(),
    };
    if round.input.trim().is_empty() {
        return workflow_error::EmptyInput2.fail();
    }
    let production = Production::load(oci, key, None)
        .await
        .context(workflow_error::Builder2)?;
    let mut probes = HashSet::new();
    let mut incoming = HashMap::new();
    let mut uploads = BTreeMap::new();
    let mut observed = HashSet::new();
    let mut proofs = BTreeMap::new();
    let mut runtime = BTreeSet::new();
    let mut received = Vec::new();
    for (system, &source) in &selection {
        let frozen = match round
            .receive(session, dir, system, source, oci, &production)
            .await
            .attach()
        {
            Ok(value) => value,
            Err(error) => {
                diagnostic!("{system} 回执拒收\n{}", error.backtrace().error_message());
                round.rejected.insert(
                    *system,
                    Rejection::Receipt {
                        reason: error.into(),
                    },
                );
                public_warning!("{system} 回执缺失或核验失败，已排除此平台");
                continue;
            }
        };
        // 先检查所有有效回执的内容。隔离不能掩盖同一路径的冲突。
        for item in &frozen.submission.capture.paths {
            let hash = item.path.hash().clone();
            let message = content(item);
            check_content(&mut incoming, &hash, &message).context(workflow_error::Builder2)?;
            if production
                .entries
                .get(&hash)
                .is_some_and(|entry| entry.fingerprint() != message)
                || production
                    .ledger
                    .missing_content
                    .get(&hash)
                    .is_some_and(|proof| proof.fingerprint() != message)
            {
                return workflow_error::PublicationConflict2.fail();
            }
        }
        received.push((system, frozen));
    }
    // 先采纳本轮修复候选。旧件只能跟随核实可恢复的路径，不能用隔离前的上传授权解除隔离。
    received.sort_by_key(|(_, frozen)| BuildRound::from(frozen.attempt) != attempt);
    let mut remaining = None;
    for (system, frozen) in received {
        let capture = &frozen.submission.capture;
        if BuildRound::from(frozen.attempt) != attempt {
            if remaining.is_none() {
                remaining = Some(remaining_isolation(&production, &uploads).attach()?);
            }
            if let Some(hidden) = &remaining
                && capture
                    .paths
                    .iter()
                    .any(|item| hidden.contains(item.path.hash()))
            {
                diagnostic!("{system} 回执包含仍隔离的路径");
                round.rejected.insert(*system, Rejection::Isolated {});
                public_warning!("{system} 原回执包含仍隔离的路径，已排除此平台");
                continue;
            }
        }
        if !probes.insert(
            capture
                .probe
                .clone()
                .context(workflow_error::MissingProbe2)?,
        ) {
            return workflow_error::DuplicateProbe2.fail();
        }
        for path in &capture.runtime {
            runtime.insert(path.hash().clone());
        }
        for item in &capture.paths {
            let hash = item.path.hash().clone();
            if production.entries.contains_key(&hash) {
                observed.insert(hash.clone());
            }
            if !capture.private.contains_key(&hash) {
                proofs.insert(
                    hash.clone(),
                    official::local(item, &incoming[&hash])
                        .context(workflow_error::Core2)?
                        .context(workflow_error::OfficialProof2)?,
                );
            }
        }
        for (hash, candidate) in &capture.private {
            observed.insert(hash.clone());
            if candidate.staged {
                uploads.entry(hash.clone()).or_insert(
                    ExportedStorePath::verify(oci, candidate.entry.clone(), key)
                        .context(workflow_error::Builder2)?,
                );
            }
        }
        round.receipts.insert(*system, frozen);
    }
    if !round.has_current_receipt() {
        return workflow_error::NoReceipts2 {
            value: round.rejected,
        }
        .fail();
    }
    let official = if level == Level::Full {
        runtime.retain(|hash| !observed.contains(hash));
        official_archives(&runtime).await.attach()?
    } else {
        BTreeMap::new()
    };
    let prepared = production
        .prepare(
            oci,
            uploads.into_values().collect(),
            &observed,
            proofs.into_values().collect(),
        )
        .await
        .context(workflow_error::Builder2)?;
    let deadline = ExpiresAt::after(prepared.frozen_at().utc(), snapshot_ttl_hours)
        .context(workflow_error::Core2)?;
    let expires_at = round
        .receipts
        .values()
        .map(|f| f.submission.expires_at)
        .fold(deadline, ExpiresAt::min);
    PlanDraft {
        prepared,
        round,
        level,
        expires_at,
        official,
        expected,
        selection,
        publisher: session.attempt().context(workflow_error::Artifact2)?,
        source_ref,
    }
    .freeze(session)
    .attach()
}

// 仅预测旧回执能否参与。实际解除隔离仍须由 Production 复核清单、正文和完整引用图。
fn remaining_isolation(
    production: &Production,
    uploads: &BTreeMap<StoreHash, ExportedStorePath>,
) -> Result<HashSet<StoreHash>> {
    let mut ledger = production.ledger.clone();
    let mut restored = HashSet::new();
    for (hash, upload) in uploads {
        if ledger.unverified.remove(hash) {
            ledger
                .unresolved
                .remove(&upload.entry().narinfo_meta.store_path);
        }
        if matches!(
            ledger.isolated.get(hash),
            Some(Isolation::Archive | Isolation::Manifest)
        ) {
            ledger.isolated.remove(hash);
            restored.insert(&upload.entry().nar_digest);
        }
    }
    ledger.isolated.retain(|hash, reason| {
        *reason != Isolation::Archive || !restored.contains(&production.entries[hash].nar_digest)
    });
    isolated(&production.entries, &ledger).context(workflow_error::Builder2)
}

pub(crate) enum Job {
    Prepare {
        oci: Access<Publish>,
        receipts_dir: PathBuf,
        level: Level,
        snapshot_ttl_hours: NonZeroU32,
    },
    Commit {
        oci: Access<Publish>,
        input: PathBuf,
    },
    Recover {
        oci: Registry,
        input: PathBuf,
    },
}

pub(crate) async fn run(job: Job, ctx: &Inputs, round: BuildRound, output: &Path) -> Result<()> {
    let current = ctx.run_attempt.context(workflow_error::NoAttempt2)?;
    if !in_actions() || round > current.into() {
        return workflow_error::Environment2.fail();
    }
    let reader: &Registry = match &job {
        Job::Prepare { oci, .. } | Job::Commit { oci, .. } => oci,
        Job::Recover { oci, .. } => oci,
    };
    let session =
        &Run::new(ctx, Some(reader.repo().clone()), None).context(workflow_error::Artifact2)?;
    session.key().context(workflow_error::Artifact2)?;
    let key = ctx.public_key().context(workflow_error::Cli2)?;
    check_scheduling(reader)
        .await
        .context(workflow_error::Builder2)?;
    match job {
        Job::Recover { oci, input } => {
            let (plan, _) = Plan::open(session, &input, round).attach()?;
            let record = plan.recover(&oci).await.attach()?;
            seal_round(output, record).context(workflow_error::Artifact2)?;
        }
        Job::Prepare {
            oci,
            receipts_dir,
            level,
            snapshot_ttl_hours,
        } => {
            let plan = prepare(
                &oci,
                session,
                &receipts_dir,
                round,
                level,
                snapshot_ttl_hours,
                key,
            )
            .await
            .attach()?;
            seal_round(output, plan.record()).context(workflow_error::Artifact2)?;
        }
        Job::Commit { oci, input } => {
            let (plan, publisher) = Plan::open(session, &input, round).attach()?;
            if publisher != current {
                return workflow_error::PlanIdentity2.fail();
            }
            let record = CommitPlan(&plan).publish(&oci).await.attach()?;
            seal_round(output, record).context(workflow_error::Artifact2)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
