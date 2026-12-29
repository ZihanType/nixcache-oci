//! 先验证各平台的独立回执，再对全部有效路径作一次不可拆分的合并。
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
    RunAttempt, RunId, StoreHash, SystemArch, retention::Isolation, timestamp, validate_store_path,
};
use nixcache_ghcr::{ContentDigest, OciClient, ReqwestTransport, create_tokio_reqwest_client};
use serde::{Deserialize, Serialize};
use serde_json::to_vec;
use time::{Duration, UtcDateTime};

use crate::{
    artifact::{Purpose, Run, open_receipt, open_round, seal_round},
    cli::ReadArgs,
    init::check_scheduling,
    inputs::{Inputs, in_actions},
    nix::{exporter::ExportedStorePath, official},
    production::{Prepared, Production, isolated},
    receipt::{Submission, check_content, content},
    snapshot::{Reason, cache::official_archives},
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
        round: RunAttempt,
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
        round: RunAttempt,
        #[command(flatten)]
        target: ReadArgs,
    },
    /// 按原生产清单摘要只读核实提交，补齐发布记录
    Recover {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        round: RunAttempt,
        #[command(flatten)]
        target: ReadArgs,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenReceipt {
    pub(crate) attempt: RunAttempt,
    pub(crate) body: String,
    pub(crate) digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Round {
    pub(crate) repo: String,
    pub(crate) run: RunId,
    pub(crate) attempt: RunAttempt,
    pub(crate) input: String,
    pub(crate) receipts: BTreeMap<SystemArch, FrozenReceipt>,
    pub(crate) rejected: BTreeMap<SystemArch, Rejection>,
}

/// 仅保存在加密计划内。公开验收统计只使用是否排除了回执这一事实。
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Rejection {
    Isolated,
    Receipt { category: Failure, detail: String },
}

/// 计划和发布记录使用不同的认证用途，正文逐字节相同。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    pub(crate) round: Round,
    pub(crate) prepared: Prepared,
    pub(crate) expected: BTreeSet<SystemArch>,
    pub(crate) selection: BTreeMap<SystemArch, RunAttempt>,
    pub(crate) source_ref: Option<String>,
    pub(crate) reason: Reason,
    pub(crate) official: BTreeMap<StoreHash, String>,
    publisher: RunAttempt,
}

pub(crate) fn digest(body: &str) -> String {
    ContentDigest::from_bytes(body.as_bytes()).to_string()
}

fn selection(
    ctx: &Inputs,
    round: RunAttempt,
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
            .any(|(name, n)| !expected.contains(name) || *n > round)
    {
        return Err(WorkflowError::SourceSelection);
    }
    Ok((expected, attempts))
}

impl Round {
    pub(crate) fn has_current_receipt(&self) -> bool {
        self.receipts
            .values()
            .any(|receipt| receipt.attempt == self.attempt)
    }

    pub(crate) fn submission(
        &self,
        system: &SystemArch,
        attempt: RunAttempt,
        body: &str,
        key: &str,
    ) -> Result<Submission> {
        let submission: Submission = from_str(body)?;
        submission.validate(key)?;
        let capture = &submission.capture;
        let receipt = &submission.receipt;
        let origin = &receipt.origin;
        if receipt.repo != self.repo
            || receipt.system != *system
            || capture.input.as_ref() != Some(&self.input)
            || capture.attempt != Some(attempt)
            || origin.run_attempt != attempt
            || origin.run_id != self.run
            || attempt > self.attempt
            || capture.probe.is_none()
            || capture.private.values().any(|candidate| {
                candidate.staged
                    && (candidate.entry.system != Some(receipt.system)
                        || candidate.entry.origin.as_ref() != Some(&receipt.origin))
            })
        {
            return Err(WorkflowError::ReceiptIdentity);
        }
        Ok(submission)
    }

    async fn receive(
        &self,
        session: &Run<'_>,
        dir: &Path,
        system: &SystemArch,
        attempt: RunAttempt,
        oci: &Registry,
        production: &Production,
    ) -> Result<(String, Submission)> {
        let key = session.inputs.public_key()?;
        let path = dir.join(format!("receipt-{system}.enc"));
        let body = open_receipt(session, &path, *system, attempt, &self.input)?;
        let submission = self.submission(system, attempt, &body, key)?;
        let issued =
            timestamp::parse(&submission.receipt.timestamp).ok_or(WorkflowError::Timestamp)?;
        let now = UtcDateTime::now();
        if now < issued || now - issued >= Duration::days(2) {
            return Err(WorkflowError::Expired);
        }
        let private = &submission.capture.private;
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
                    .ok_or(WorkflowError::MissingSize)?;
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
                    match oci.blobs().head_size(digest.as_str()).await {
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
        Ok((body, submission))
    }
}

async fn prepare(
    oci: &Registry,
    session: &Run<'_>,
    dir: &Path,
    attempt: RunAttempt,
    reason: Reason,
    key: &str,
) -> Result<Plan> {
    let (expected, selection) = selection(session.inputs, attempt)?;
    let mut round = Round {
        run: session.id()?,
        repo: oci.repo().into(),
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
        let (body, submission) = match round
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
        for item in &submission.capture.paths {
            let hash = validate_store_path(&item.path)?;
            let message = content(item)?;
            check_content(&mut incoming, &hash, &message)?;
            if production
                .entries
                .get(&hash)
                .is_some_and(|entry| entry.fingerprint().as_ref() != Some(&message))
                || production
                    .ledger
                    .missing_content
                    .get(&hash)
                    .is_some_and(|proof| proof.fingerprint != message)
            {
                return Err(WorkflowError::PublicationConflict);
            }
        }
        received.push((system, source, body, submission));
    }
    // 先采纳本轮修复候选。旧件只能跟随核实可恢复的路径，不能用隔离前的上传授权解除隔离。
    received.sort_by_key(|(_, source, _, _)| *source != attempt);
    let mut remaining = None;
    for (system, source, body, submission) in received {
        let capture = submission.into_capture();
        if source != attempt {
            if remaining.is_none() {
                remaining = Some(remaining_isolation(&production, &uploads)?);
            }
            if let Some(hidden) = &remaining
                && capture.paths.iter().any(|item| {
                    validate_store_path(&item.path).is_ok_and(|hash| hidden.contains(&hash))
                })
            {
                round.rejected.insert(*system, Rejection::Isolated);
                eprintln!("{system} 原回执包含仍隔离的路径，已排除此平台");
                continue;
            }
        }
        if !probes.insert(capture.probe.ok_or(WorkflowError::MissingProbe)?) {
            return Err(WorkflowError::DuplicateProbe);
        }
        for path in capture.runtime {
            runtime.insert(validate_store_path(&path)?);
        }
        for item in capture.paths {
            let hash = validate_store_path(&item.path)?;
            if production.entries.contains_key(&hash) {
                observed.insert(hash.clone());
            }
            if !capture.private.contains_key(&hash) {
                proofs.insert(
                    hash.clone(),
                    official::local(&item, &incoming[&hash]).ok_or(WorkflowError::OfficialProof)?,
                );
            }
        }
        for (hash, candidate) in capture.private {
            observed.insert(hash.clone());
            if candidate.staged {
                uploads.entry(hash.clone()).or_insert(ExportedStorePath {
                    store_hash: hash,
                    manifest_digest: candidate.manifest_digest,
                    file_size: candidate
                        .entry
                        .narinfo_meta
                        .file_size
                        .ok_or(WorkflowError::MissingSize)?,
                    index_entry: candidate.entry,
                });
            }
        }
        round.receipts.insert(
            *system,
            FrozenReceipt {
                attempt: source,
                digest: digest(&body),
                body,
            },
        );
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
    Ok(Plan {
        prepared,
        round,
        reason,
        official,
        expected,
        selection,
        publisher: session.attempt()?,
        source_ref: session.inputs.source_ref()?,
    })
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
                .remove(&upload.index_entry.narinfo_meta.store_path);
        }
        if matches!(
            ledger.isolated.get(hash),
            Some(Isolation::Archive | Isolation::Manifest)
        ) {
            ledger.isolated.remove(hash);
            restored.insert(&upload.index_entry.nar_digest);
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
    if !in_actions() || round > current {
        return Err(WorkflowError::Environment);
    }
    let (repo, registry, credentials) = target.oci.authenticated(&target.auth)?;
    let session = &Run::new(ctx, target.oci.repo.clone(), None)?;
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
            plan.validate(session).await?;
            seal_round(
                session,
                &target.output,
                Purpose::Plan,
                round,
                &to_vec(&plan)?,
            )?;
        }
        Publication::Commit { input, .. } | Publication::Recover { input, .. } => {
            let raw = open_round(session, input, Purpose::Plan, round)?;
            let plan: Plan = from_slice(&raw)?;
            if (!recover && plan.publisher != current)
                || plan.publisher > current
                || plan.round.attempt != round
                || plan.round.repo != repo
                || plan.prepared.digest != digest(&plan.prepared.body)
                || {
                    let (expected, selected) = selection(ctx, round)?;
                    expected != plan.expected || selected != plan.selection
                }
            {
                return Err(WorkflowError::PlanIdentity);
            }
            plan.validate(session).await?;
            // 即使提交请求的响应丢失，也只允许按计划摘要读取原字节，绝不重放 PUT。
            if recover || plan.prepared.commit(&oci).await.is_err() {
                let prepared = &plan.prepared;
                let Some((body, actual)) =
                    oci.manifests().get_with_digest(&prepared.digest).await?
                else {
                    return Err(WorkflowError::UnconfirmedCommit);
                };
                if actual != prepared.digest || body != prepared.body {
                    return Err(WorkflowError::CommitContent);
                }
                let digest = ContentDigest::parse(&actual)?;
                let published = Production::load(&oci, &key, Some(&digest)).await?;
                for (hash, entry) in &prepared.selected {
                    if published.entries.get(hash).map(AsRef::as_ref) != Some(entry) {
                        return Err(WorkflowError::SelectedArchive);
                    }
                }
            }
            seal_round(session, &target.output, Purpose::Snapshot, round, &raw)?;
        }
    }
    Ok(())
}

pub async fn run(operation: Publication, ctx: &Inputs) -> Result<()> {
    execute(operation, ctx).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixcache_core::json::JsonError;

    #[test]
    fn repeated_receipt_origin_is_rejected_before_selection() {
        for later in [1, 2] {
            let ctx = Inputs {
                expect_systems: Some("x86_64-linux".into()),
                receipt_attempts: Some(format!(r#"{{"x86_64-linux":1,"x86_64-linux":{later}}}"#)),
                ..Default::default()
            };
            assert!(matches!(
                selection(&ctx, 2.try_into().unwrap()),
                Err(WorkflowError::Decode(JsonError::DuplicateKey(_)))
            ));
        }
    }
}
