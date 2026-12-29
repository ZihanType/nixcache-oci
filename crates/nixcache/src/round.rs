//! 先验证各平台的独立回执，再对全部有效路径作一次不可拆分的合并。
use nixcache_core::PublicKey;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    result,
};

use crate::workflow::{Failure, WorkflowError};
use clap::Subcommand;
use nixcache_core::NarDigest;
use nixcache_ghcr::OciError;
use std::fmt;
use thiserror::Error;

#[derive(Debug, Error)]
enum ReadError {
    #[error("原回执受控清单缺失 {0}")]
    MissingManifest(StoreHash),
    #[error("受控清单读取失败 {0}，{1}")]
    Manifest(StoreHash, #[source] OciError),
    #[error("正文读取失败 {0}，{1}")]
    Body(NarDigest, #[source] OciError),
    #[error("正文 {digest} 预期 {expected} 字节，实际 {actual:?}")]
    BodySize {
        digest: NarDigest,
        expected: u64,
        actual: Option<u64>,
    },
}
#[derive(Debug, Error)]
pub struct ReadErrors {
    first: Box<ReadError>,
    rest: Vec<ReadError>,
}
impl fmt::Display for ReadErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.first)?;
        for e in &self.rest {
            write!(
                f,
                "
{e}"
            )?;
        }
        Ok(())
    }
}

use futures_util::{StreamExt, stream};
use nixcache_core::json::{from_slice, from_str};
use nixcache_core::{
    BuildRound, Repository, RunAttempt, RunId, SnapshotId, StoreHash, SystemArch,
    retention::Isolation,
};
use nixcache_ghcr::{ContentDigest, OciClient, ReqwestTransport, create_tokio_reqwest_client};
use serde::{Deserialize, Deserializer, Serialize, de::Error as DeError};
use serde_json::to_vec;
use time::{Duration, UtcDateTime};
use zeroize::Zeroizing;

use crate::{
    artifact::{Purpose, Run, open_receipt, open_round, seal_round},
    cli::ReadArgs,
    init::check_scheduling,
    inputs::{Inputs, in_actions},
    nix::{exporter::ExportedStorePath, official},
    production::{Prepared, Production, commit_plan, isolated},
    receipt::{Submission, check_content, content},
    snapshot::{Reason, Snapshot, SnapshotInput, cache::official_archives},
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
        reason: Reason,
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
struct FrozenReceipt {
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
    fn parse(attempt: RunAttempt, body: String) -> Result<Self> {
        let digest = ContentDigest::from_bytes(body.as_bytes());
        let submission: Submission = from_str(&body)?;
        if submission.receipt.origin.run_attempt != attempt {
            return Err(WorkflowError::ReceiptIdentity);
        }
        Ok(Self {
            attempt,
            body,
            digest,
            submission,
        })
    }
}

impl TryFrom<ReceiptWire> for FrozenReceipt {
    type Error = WorkflowError;
    fn try_from(wire: ReceiptWire) -> Result<Self> {
        let receipt = Self::parse(wire.attempt, wire.body)?;
        if receipt.digest != wire.digest {
            return Err(WorkflowError::ReceiptDigest);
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

/// 仅保存在加密计划内。公开验收统计只使用是否排除了回执这一事实。
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Rejection {
    Isolated,
    Receipt { category: Failure, detail: String },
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
    reason: Reason,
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

    // 提交响应丢失时只读回查，不重放 PUT。回查失败仍保留首次提交错误。
    async fn publish(&self, oci: &Registry) -> Result<Record<'_>> {
        match commit_plan(self, oci).await {
            Ok(()) => Ok(Record {
                plan: self,
                purpose: Purpose::Snapshot,
            }),
            Err(commit) => self
                .recover(oci)
                .await
                .map_err(|error| WorkflowError::CommitAndRead {
                    commit: Box::new(commit),
                    source: Box::new(error),
                }),
        }
    }

    async fn recover(&self, oci: &Registry) -> Result<Record<'_>> {
        let prepared = self.prepared();
        let Some(actual) = oci.manifests().get_with_digest(prepared.digest()).await? else {
            return Err(WorkflowError::UnconfirmedCommit);
        };
        if actual.digest() != prepared.digest() || actual.body() != prepared.body() {
            return Err(WorkflowError::CommitContent);
        }
        let published = Production::load(oci, self.key(), Some(prepared.digest())).await?;
        self.snapshot.check_published(&published)?;
        Ok(Record {
            plan: self,
            purpose: Purpose::Snapshot,
        })
    }

    fn open(session: &'a Run<'a>, path: &Path, round: BuildRound, commit: bool) -> Result<Self> {
        let bytes = open_round(session, path, Purpose::Plan, round)?;
        let draft: PlanDraft = from_slice(&bytes)?;
        let (expected, selected) = selection(session.inputs, round)?;
        if (commit && draft.publisher != session.attempt()?)
            || expected != draft.expected
            || selected != draft.selection
        {
            return Err(WorkflowError::PlanIdentity);
        }
        let snapshot = draft.check(session, round, session.id()?, session.attempt()?, &bytes)?;
        Ok(Self {
            session,
            snapshot,
            bytes,
            round,
        })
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
    let draft: PlanDraft = from_slice(bytes)?;
    draft.check(session, round, run, attempt, bytes)
}

impl PlanDraft {
    fn freeze<'a>(self, session: &'a Run<'a>) -> Result<Plan<'a>> {
        let bytes = Zeroizing::new(to_vec(&self)?);
        let round = self.round.attempt;
        let snapshot = self.check(session, round, session.id()?, session.attempt()?, &bytes)?;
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
        let key = session.inputs.public_key()?.to_owned();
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
            return Err(WorkflowError::SnapshotOrigin);
        }
        origin.check_sources(
            &self.expected,
            &self.selection,
            &key,
            self.prepared.created(),
        )?;
        let round = self.round;
        Snapshot::try_new(SnapshotInput {
            key,
            prepared: self.prepared,
            reason: self.reason,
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

fn selection(
    ctx: &Inputs,
    round: BuildRound,
) -> Result<(BTreeSet<SystemArch>, BTreeMap<SystemArch, RunAttempt>)> {
    let systems = ctx
        .expect_systems
        .as_deref()
        .ok_or(WorkflowError::MissingPlatforms)?;
    let mut expected = BTreeSet::new();
    for system in systems.split(',') {
        let arch = SystemArch::parse_strict(system)?;
        if arch.as_str() != system || !expected.insert(arch) {
            return Err(WorkflowError::DuplicatePlatform);
        }
    }
    let attempts: BTreeMap<SystemArch, RunAttempt> = from_str(
        ctx.receipt_attempts
            .as_deref()
            .ok_or(WorkflowError::MissingSources)?,
    )?;
    if attempts.is_empty()
        || attempts
            .iter()
            .any(|(name, n)| !expected.contains(name) || BuildRound::from(*n) > round)
    {
        return Err(WorkflowError::SourceSelection);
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
            || self.receipts.len() + self.rejected.len() != selected.len()
            || selected.iter().any(|(system, source)| {
                !expected.contains(system)
                    || BuildRound::from(*source) > self.attempt
                    || match (self.receipts.get(system), self.rejected.get(system)) {
                        (Some(receipt), None) => receipt.attempt != *source,
                        (None, Some(Rejection::Isolated)) => {
                            BuildRound::from(*source) == self.attempt
                        }
                        (None, Some(Rejection::Receipt { detail, .. })) => detail.is_empty(),
                        (Some(_), Some(_)) | (None, None) => true,
                    }
            })
        {
            return Err(WorkflowError::SourceSelection);
        }
        for (system, frozen) in &self.receipts {
            self.check_receipt(system, frozen, key, frozen_at)?;
        }
        Ok(())
    }

    fn check_receipt(
        &self,
        system: &SystemArch,
        frozen: &FrozenReceipt,
        key: &PublicKey,
        at: UtcDateTime,
    ) -> Result<()> {
        let submission = &frozen.submission;
        let receipt = &submission.receipt;
        if receipt.repo != self.repo
            || receipt.system != *system
            || submission.capture.input.as_ref() != Some(&self.input)
            || receipt.origin.run_id != self.run
            || BuildRound::from(frozen.attempt) > self.attempt
            || receipt.public_key.as_ref() != Some(key)
        {
            return Err(WorkflowError::ReceiptIdentity);
        }
        // 复用期限为签发起 48 小时。重试按首次冻结时刻判断资格，不推迟验收窗口。
        let issued = receipt.timestamp.utc();
        if at < issued || at - issued >= Duration::days(2) {
            return Err(WorkflowError::Expired);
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
    ) -> Result<FrozenReceipt> {
        let key = session.inputs.public_key()?;
        let path = dir.join(format!("receipt-{system}.enc"));
        let body = open_receipt(session, &path, *system, attempt, &self.input)?;
        let frozen = FrozenReceipt::parse(attempt, body)?;
        self.check_receipt(system, &frozen, key, UtcDateTime::now())?;
        let private = &frozen.submission.capture.private;
        for (hash, candidate) in private {
            if oci.paths().verify(&candidate.entry, key)? != *hash
                || (!candidate.staged && !production.entries.contains_key(hash))
            {
                return Err(WorkflowError::Manifest);
            }
        }
        if attempt != session.attempt()? {
            // 跨尝试重新核对每条路径的原始清单，按压缩摘要去重查询正文。
            let mut blobs = HashMap::new();
            for candidate in private.values() {
                let entry = &candidate.entry;
                let size = entry
                    .narinfo_meta
                    .file_size
                    .ok_or(WorkflowError::MissingSize)?
                    .get();
                if blobs
                    .insert(&entry.nar_digest, size)
                    .is_some_and(|prior| prior != size)
                {
                    return Err(WorkflowError::SharedSize);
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
                    {
                        Ok(true) => None,
                        Ok(false) => Some(ReadError::MissingManifest(hash.clone())),
                        Err(error) => Some(ReadError::Manifest(hash.clone(), error)),
                    }
                })
                .buffer_unordered(VERIFY_CONCURRENCY)
                .collect::<Vec<_>>()
                .await;
            let bodies = stream::iter(blobs)
                .map(|(digest, expected)| async move {
                    match oci.blobs().head_size(&ContentDigest::from(digest)).await {
                        Ok(Some(actual)) if expected == actual => None,
                        Ok(actual) => Some(ReadError::BodySize {
                            digest: digest.clone(),
                            expected,
                            actual,
                        }),
                        Err(error) => Some(ReadError::Body(digest.clone(), error)),
                    }
                })
                .buffer_unordered(VERIFY_CONCURRENCY)
                .collect::<Vec<_>>()
                .await;
            let mut failures = manifests.into_iter().chain(bodies).flatten();
            if let Some(first) = failures.next() {
                return Err(ReadErrors {
                    first: Box::new(first),
                    rest: failures.collect(),
                }
                .into());
            }
        }
        Ok(frozen)
    }
}

async fn prepare<'a>(
    oci: &Registry,
    session: &'a Run<'a>,
    dir: &Path,
    attempt: BuildRound,
    reason: Reason,
    key: &PublicKey,
) -> Result<Plan<'a>> {
    let (expected, selection) = selection(session.inputs, attempt)?;
    let source_ref = session.inputs.source_ref()?;
    let mut round = RoundDraft {
        run: session.id()?,
        repo: oci.repo().clone(),
        attempt,
        input: session.inputs.input()?.ok_or(WorkflowError::MissingInput)?,
        receipts: BTreeMap::new(),
        rejected: BTreeMap::new(),
    };
    if round.input.trim().is_empty() {
        return Err(WorkflowError::EmptyInput);
    }
    let production = Production::load(oci, key, None).await?;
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
        {
            Ok(value) => value,
            Err(error) => {
                round.rejected.insert(
                    *system,
                    Rejection::Receipt {
                        category: Failure::from(&error),
                        detail: error.to_string(),
                    },
                );
                eprintln!("{system} 回执缺失或核验失败，已排除此平台");
                continue;
            }
        };
        // 先检查所有有效回执的内容。隔离不能掩盖同一路径的冲突。
        for item in &frozen.submission.capture.paths {
            let hash = item.path.hash().clone();
            let message = content(item)?;
            check_content(&mut incoming, &hash, &message)?;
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
                return Err(WorkflowError::PublicationConflict);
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
                remaining = Some(remaining_isolation(&production, &uploads)?);
            }
            if let Some(hidden) = &remaining
                && capture
                    .paths
                    .iter()
                    .any(|item| hidden.contains(item.path.hash()))
            {
                round.rejected.insert(*system, Rejection::Isolated);
                eprintln!("{system} 原回执包含仍隔离的路径，已排除此平台");
                continue;
            }
        }
        if !probes.insert(capture.probe.clone().ok_or(WorkflowError::MissingProbe)?) {
            return Err(WorkflowError::DuplicateProbe);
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
                    official::local(item, &incoming[&hash]).ok_or(WorkflowError::OfficialProof)?,
                );
            }
        }
        for (hash, candidate) in &capture.private {
            observed.insert(hash.clone());
            if candidate.staged {
                uploads
                    .entry(hash.clone())
                    .or_insert(ExportedStorePath::verify(
                        oci,
                        candidate.entry.clone(),
                        key,
                    )?);
            }
        }
        round.receipts.insert(*system, frozen);
    }
    if !round.has_current_receipt() {
        return Err(WorkflowError::NoReceipts(round.rejected));
    }
    let reason = if production.entries.is_empty() && !reason.full() {
        Reason::Bootstrap
    } else {
        reason
    };
    let official = if reason.full() {
        runtime.retain(|hash| !observed.contains(hash));
        official_archives(&runtime).await?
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
        .await?;
    PlanDraft {
        prepared,
        round,
        reason,
        official,
        expected,
        selection,
        publisher: session.attempt()?,
        source_ref,
    }
    .freeze(session)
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
    Ok(isolated(&production.entries, &ledger)?)
}

async fn execute(operation: Publication, ctx: &Inputs) -> Result<()> {
    let (round, target) = match &operation {
        Publication::Prepare { round, target, .. }
        | Publication::Commit { round, target, .. }
        | Publication::Recover { round, target, .. } => (*round, target),
    };
    let current = ctx.run_attempt.ok_or(WorkflowError::NoAttempt)?;
    if !in_actions() || round > current.into() {
        return Err(WorkflowError::Environment);
    }
    let (repo, registry, credentials) = target.oci.authenticated(&target.auth)?;
    let session = &Run::new(ctx, Some(repo.clone()), None)?;
    session.key()?;
    let key = ctx.public_key()?.to_owned();
    let recover = matches!(operation, Publication::Recover { .. });
    let oci =
        create_tokio_reqwest_client(&registry, &repo, credentials, !recover, ctx.transport())?;
    check_scheduling(&oci).await?;
    match &operation {
        Publication::Prepare {
            receipts_dir,
            reason,
            ..
        } => {
            let plan = prepare(&oci, session, receipts_dir, round, *reason, &key).await?;
            seal_round(&target.output, plan.record())?;
        }
        Publication::Commit { input, .. } | Publication::Recover { input, .. } => {
            let plan = Plan::open(session, input, round, !recover)?;
            let record = if recover {
                plan.recover(&oci).await?
            } else {
                plan.publish(&oci).await?
            };
            seal_round(&target.output, record)?;
        }
    }
    Ok(())
}

pub async fn run(operation: Publication, ctx: &Inputs) -> Result<()> {
    execute(operation, ctx).await
}

#[cfg(test)]
mod tests;
