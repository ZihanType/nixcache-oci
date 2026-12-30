//! 验收诊断只决定复核范围。用原快照和当前生产索引双重核对写入依据。
use error2::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::Path,
    result,
    sync::Arc,
};

use nixcache_core::json::from_slice;
use nixcache_core::{
    IndexEntry, PublicKey, RunAttempt, RunId, StoreHash, UploadLedgerDraft,
    retention::{Isolation, Retry},
};
use nixcache_ghcr::{OciClient, ReqwestTransport};
use serde::{Serialize, Serializer};
use serde_json::to_string;
use thiserror::Error;

use super::{
    AuthTokenArgs, Diagnostic, ManagedArchive, OciTargetArgs, Result, Run, WorkflowError,
    archives::verify_uploaded,
    checks::{Head, Manifest, Status::*, download_status},
    create_tokio_reqwest_client,
};
use crate::{
    BuilderError,
    artifact::{RepairSource, open_repair},
    init::check_scheduling,
    production::{Production, ProductionDraft, Staged, publication_time},
    round::restore_snapshot,
};

#[derive(Default, Serialize)]
struct Summary {
    retry: bool,
    isolated: usize,
    released: usize,
    restored: usize,
    skipped: usize,
    #[serde(serialize_with = "count")]
    uncertain: Vec<RecheckFailure>,
}

type Registry = OciClient<ReqwestTransport>;

async fn connect(session: &Run<'_>, auth: AuthTokenArgs, write: bool) -> Result<Registry> {
    let target = OciTargetArgs::from_target(session.target.as_ref())?;
    let (repo, registry, credentials) = target.authenticated(&auth)?;
    let oci = create_tokio_reqwest_client(
        &registry,
        &repo,
        credentials,
        write,
        session.inputs.transport(),
    )
    .attach()?;
    check_scheduling(&oci).await?;
    Ok(oci)
}

async fn stage(oci: &Registry, production: ProductionDraft) -> Result<Staged> {
    Ok(production
        .stage(oci, HashSet::new(), publication_time())
        .await?)
}

// 公开摘要只给出计数，逐项的复核阶段和失败原因保留在本地错误中。
fn count<S: Serializer>(
    failures: &[RecheckFailure],
    serializer: S,
) -> result::Result<S::Ok, S::Error> {
    failures.len().serialize(serializer)
}

#[derive(Debug, Error)]
enum ReviewError {
    #[error("无法确认 HEAD 结果 {0:?}")]
    Head(Head),
    #[error("HEAD 与正文复核不符，HEAD {head:?}，正文读取 {source}")]
    Read { head: Head, source: BuilderError },
    #[error("HEAD 与正文复核不符，HEAD {head:?}，正文实际 {actual} 字节")]
    UnexpectedBody { head: Head, actual: u64 },
}

#[must_use]
#[derive(Debug, Clone)]
enum Reviewed {
    Present,
    Missing,
    Conflict,
    Uncertain(Arc<ReviewError>),
}

#[derive(Debug)]
struct RecheckFailure {
    hash: StoreHash,
    expected: ManagedArchive,
    manifest: Option<Manifest>,
    body: Reviewed,
}

#[derive(Debug, Error)]
pub struct RepairFailures {
    uncertain: Vec<RecheckFailure>,
    #[source]
    source: Option<Box<WorkflowError>>,
}

impl fmt::Display for RepairFailures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(source) = &self.source {
            writeln!(f, "修复未完成，{source}")?;
        }
        for failure in &self.uncertain {
            write!(
                f,
                "路径 {} 复核未通过，预期 {:?}，清单 {:?}，正文 ",
                failure.hash, failure.expected, failure.manifest
            )?;
            match &failure.body {
                Reviewed::Uncertain(error) => writeln!(f, "{error}")?,
                Reviewed::Present => writeln!(f, "存在")?,
                Reviewed::Missing => writeln!(f, "缺失")?,
                Reviewed::Conflict => writeln!(f, "冲突")?,
            }
        }
        Ok(())
    }
}

async fn inspect(oci: &Registry, entry: &IndexEntry, expected: &ManagedArchive) -> Reviewed {
    let head = expected.observe_blob(oci).await;
    let status = expected.head_status(&head);
    if matches!(status, Some(Authentication | Timeout | Transient)) {
        return Reviewed::Uncertain(Arc::new(ReviewError::Head(head)));
    }
    let body = verify_uploaded(oci, entry).await;
    match (status, body) {
        (None, Ok(_)) => Reviewed::Present,
        (None | Some(Conflict), Err(error)) if download_status(&error) == Conflict => {
            Reviewed::Conflict
        }
        (Some(Missing), Err(error)) if download_status(&error) == Missing => Reviewed::Missing,
        (_, Err(source)) => Reviewed::Uncertain(Arc::new(ReviewError::Read { head, source })),
        (Some(_), Ok(actual)) => {
            Reviewed::Uncertain(Arc::new(ReviewError::UnexpectedBody { head, actual }))
        }
    }
}

pub(super) async fn confirm(
    session: &Run<'_>,
    input: &Path,
    diagnostics: &Path,
    run: RunId,
    attempt: RunAttempt,
    claim_retry: bool,
    auth: AuthTokenArgs,
) -> Result<()> {
    let Diagnostic::Archives { evidence, .. } = from_slice(&open_repair(
        session,
        diagnostics,
        run,
        RepairSource::Diagnostic(attempt),
    )?)
    .attach()?
    else {
        return Err(WorkflowError::NotRepairable);
    };
    let identity = evidence.identity();
    if identity.run() != run || identity.round() > attempt.into() {
        return Err(WorkflowError::DiagnosticOrigin);
    }
    let raw = open_repair(
        session,
        input,
        run,
        RepairSource::Snapshot(identity.round()),
    )?;
    let snapshot = restore_snapshot(session, &raw, identity.round(), run, attempt)?;
    if identity != &snapshot.identity {
        return Err(WorkflowError::SnapshotIdentity);
    }
    if !evidence.repairable()
        || evidence
            .faults()
            .iter()
            .any(|(hash, fault)| snapshot.archives.get(hash) != Some(fault.expected()))
    {
        return Err(WorkflowError::DiagnosticScope);
    }
    let oci = connect(session, auth, true).await?;
    let key = &snapshot.key;
    let frozen = Production::load(&oci, key, Some(snapshot.prepared().digest())).await?;
    snapshot.check_published(&frozen)?;
    let mut current = Production::load(&oci, key, None).await?.into_draft();
    let mut summary = Summary::default();
    let token = identity.digest();
    let ticket = Retry::try_new(run, identity.round(), attempt, identity.frozen_at()).attach()?;
    if claim_retry && current.ledger.retries.get(token) != Some(&ticket) {
        println!("{}", to_string(&summary)?);
        return Ok(());
    }
    let old = current.ledger.isolated.clone();
    let mut affected = HashSet::new();
    let mut bodies = HashMap::new();
    for (hash, fault) in evidence.faults() {
        let original = frozen.entries.get(hash).ok_or(WorkflowError::MissingPath)?;
        if frozen.is_isolated(hash)
            || snapshot.prepared().selected().get(hash) != Some(original.as_ref())
            || &ManagedArchive::try_from(original.as_ref())? != fault.expected()
        {
            return Err(WorkflowError::FaultIdentity);
        }
        let Some(entry) = current
            .entries
            .get(hash)
            .filter(|entry| entry.manifest == original.manifest)
        else {
            summary.skipped = summary
                .skipped
                .checked_add(1)
                .ok_or(WorkflowError::StatisticsOverflow)?;
            continue;
        };
        if !claim_retry && !fault.check_body() && !fault.check_manifest() {
            summary.skipped = summary
                .skipped
                .checked_add(1)
                .ok_or(WorkflowError::StatisticsOverflow)?;
            continue;
        }
        let expected = fault.expected();
        let manifest = expected.observe_manifest(&oci, hash, key).await;
        // 每个摘要单独复核。状态不明的正文及共享路径保留原状，不影响其他已核实的故障。
        let body = if let Some(review) = bodies.get(&entry.nar_digest) {
            Reviewed::clone(review)
        } else {
            let review = inspect(&oci, entry, expected).await;
            bodies.insert(entry.nar_digest.clone(), review.clone());
            review
        };
        if matches!(body, Reviewed::Uncertain(_))
            || matches!(
                manifest.status(),
                Some(Authentication | Timeout | Transient)
            )
        {
            summary.uncertain.push(RecheckFailure {
                hash: hash.clone(),
                expected: expected.clone(),
                manifest: Some(manifest),
                body,
            });
            continue;
        }
        if claim_retry {
            if current.is_isolated(hash)
                || !matches!(body, Reviewed::Present)
                || manifest.status().is_some()
            {
                summary.skipped = summary
                    .skipped
                    .checked_add(1)
                    .ok_or(WorkflowError::StatisticsOverflow)?;
            }
            continue;
        }
        if matches!(body, Reviewed::Missing | Reviewed::Conflict) && fault.check_body() {
            for (other, _) in current
                .entries
                .iter()
                .filter(|(_, e)| e.nar_digest == entry.nar_digest)
            {
                isolate(&mut current.ledger, other, Isolation::Archive);
            }
        } else if matches!(body, Reviewed::Present)
            && matches!(manifest.status(), Some(Missing | Conflict))
            && fault.check_manifest()
        {
            isolate(&mut current.ledger, hash, Isolation::Manifest);
            if manifest.status() == Some(Missing) {
                affected.insert(hash.clone());
            }
        } else if matches!(body, Reviewed::Present) && manifest.status().is_none() {
            affected.insert(hash.clone());
        } else {
            summary.uncertain.push(RecheckFailure {
                hash: hash.clone(),
                expected: expected.clone(),
                manifest: Some(manifest),
                body,
            });
        }
    }
    if claim_retry {
        if summary.skipped == 0 && summary.uncertain.is_empty() && ticket.active(publication_time())
        {
            current.ledger.retries.insert(token.clone(), ticket.claim());
            stage(&oci, current).await?.commit(&oci).await?;
            summary.retry = true;
        }
        return summary.finish(Ok(()));
    }
    // 其他路径已发现的复核故障不能因随后一次提交失败而丢失。
    let outcome = async {
        if old != current.ledger.isolated {
            // 不重复登记已经领取过的轮次。重跑产生的新失败不授予第二次自动调度。
            current
                .ledger
                .retries
                .entry(token.clone())
                .or_insert(ticket);
            summary.isolated = current.ledger.isolated.len().saturating_sub(old.len());
            let staged = stage(&oci, current).await?;
            staged.commit(&oci).await?;
            current = Production::load(&oci, key, None).await?.into_draft();
            if current.digest() != staged.digest() {
                return Err(WorkflowError::ProductionChanged);
            }
        }
        release(&oci, key, current, affected, &mut summary).await
    }
    .await;
    summary.finish(outcome)
}

fn isolate(ledger: &mut UploadLedgerDraft, hash: &StoreHash, cause: Isolation) {
    // 上一次修复可能尚未参与发布。再次隔离后要等下一次修复，不能沿用旧的待验标记。
    ledger.repaired.remove(hash);
    // 正文故障覆盖清单故障。已有的内容冲突或依赖缺失仍须分别处理。
    let active = ledger.isolated.entry(hash.clone()).or_insert(cause);
    if *active == Isolation::Manifest && cause == Isolation::Archive {
        *active = cause;
    }
}

impl Summary {
    fn finish(self, outcome: Result<()>) -> Result<()> {
        if outcome.is_ok() {
            println!("{}", to_string(&self)?);
        }
        if self.uncertain.is_empty() {
            return outcome;
        }
        Err(RepairFailures {
            uncertain: self.uncertain,
            source: outcome.err().map(Box::new),
        }
        .into())
    }
}

async fn release(
    oci: &Registry,
    key: &PublicKey,
    mut current: ProductionDraft,
    affected: HashSet<StoreHash>,
    summary: &mut Summary,
) -> Result<()> {
    for hash in affected {
        if !matches!(
            current.ledger.isolated.get(&hash),
            Some(Isolation::Manifest | Isolation::Archive)
        ) {
            continue;
        }
        let entry = &current.entries[&hash];
        let expected = ManagedArchive::try_from(entry.as_ref())?;
        match inspect(oci, entry, &expected).await {
            Reviewed::Present => {}
            Reviewed::Missing | Reviewed::Conflict => continue,
            body @ Reviewed::Uncertain(_) => {
                summary.uncertain.push(RecheckFailure {
                    hash,
                    expected,
                    manifest: None,
                    body,
                });
                continue;
            }
        }
        summary.restored = summary
            .restored
            .checked_add(usize::from(oci.paths().restore(entry, key).await.attach()?))
            .ok_or(WorkflowError::StatisticsOverflow)?;
        current.ledger.isolated.remove(&hash);
        current.ledger.repaired.insert(hash);
        summary.released = summary
            .released
            .checked_add(1)
            .ok_or(WorkflowError::StatisticsOverflow)?;
    }
    if summary.released > 0 {
        current.verify_releases(oci).await?;
        stage(oci, current).await?.commit(oci).await?;
    }
    Ok(())
}

pub(super) async fn recovered(session: &Run<'_>, auth: AuthTokenArgs) -> Result<()> {
    let oci = connect(session, auth, true).await?;
    let key = session.inputs.public_key()?.to_owned();
    let current = Production::load(&oci, &key, None).await?;
    let mut summary = Summary::default();
    let affected = current.ledger.isolated.keys().cloned().collect();
    let outcome = release(&oci, &key, current.into_draft(), affected, &mut summary).await;
    summary.finish(outcome)
}

pub(super) async fn retries(session: &Run<'_>, auth: AuthTokenArgs) -> Result<()> {
    let oci = connect(session, auth, false).await?;
    let key = session.inputs.public_key()?.to_owned();
    let current = Production::load(&oci, &key, None).await?;
    let now = publication_time();
    let plans = current
        .ledger
        .retries
        .values()
        .filter(|ticket| !ticket.claimed() && ticket.active(now))
        .map(Retry::snapshot)
        .collect::<Vec<_>>();
    println!("{}", to_string(&plans)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nixcache_core::{UploadLedger, json::from_str, retention::ManagedArchive as LedgerArchive};
    use time::UtcDateTime;

    use super::*;

    #[test]
    fn isolating_a_repaired_path_again_preserves_unrelated_repairs() {
        let entries: BTreeMap<StoreHash, IndexEntry> =
            from_str(include_str!("../round/selected.json")).unwrap();
        let mut draft =
            UploadLedger::new("owner/cache".into(), "ghcr.io".into(), UtcDateTime::now())
                .unwrap()
                .into_draft();
        for (hash, entry) in &entries {
            draft.uploads.insert(hash.clone(), draft.updated.clone());
            draft.manifests.insert(
                entry.manifest.as_ref().unwrap().digest.clone(),
                LedgerArchive::try_new(
                    entry.nar_digest.clone(),
                    entry.narinfo_meta.file_size.unwrap().get(),
                )
                .unwrap(),
            );
            draft.repaired.insert(hash.clone());
        }
        // 清单刚刚修复，首轮实物验收前又发现正文或清单缺失。
        let repaired = draft.finish().unwrap();
        let hash = entries.keys().next().unwrap();
        for cause in [Isolation::Archive, Isolation::Manifest] {
            let mut draft = repaired.clone().into_draft();
            isolate(&mut draft, hash, cause);
            let isolated = draft.finish().unwrap();
            assert_eq!(isolated.isolated.get(hash), Some(&cause));
            assert!(!isolated.repaired.contains(hash));
            assert_eq!(
                isolated.repaired.len(),
                entries.len().checked_sub(1).unwrap()
            );
            assert_eq!(isolated.uploads, repaired.uploads);

            let mut draft = isolated.into_draft();
            isolate(&mut draft, hash, Isolation::Archive);
            isolate(&mut draft, hash, Isolation::Manifest);
            assert_eq!(
                draft.finish().unwrap().isolated.get(hash),
                Some(&Isolation::Archive)
            );
        }
        for prior in [Isolation::Conflict, Isolation::Dependency] {
            let mut draft = repaired.clone().into_draft();
            draft.repaired.remove(hash);
            draft.isolated.insert(hash.clone(), prior);
            isolate(&mut draft, hash, Isolation::Archive);
            assert_eq!(draft.finish().unwrap().isolated.get(hash), Some(&prior));
        }
    }

    #[test]
    fn reports_all_recheck_failures_and_the_later_commit_error() {
        let entries: BTreeMap<StoreHash, IndexEntry> =
            from_str(include_str!("../round/selected.json")).unwrap();
        let mut summary = Summary::default();
        for (hash, entry) in &entries {
            let head = Head::Measured { observed_size: 1 };
            summary.uncertain.push(RecheckFailure {
                hash: hash.clone(),
                expected: ManagedArchive::try_from(entry).unwrap(),
                manifest: Some(Manifest::Present),
                body: Reviewed::Uncertain(Arc::new(ReviewError::UnexpectedBody {
                    head,
                    actual: 3,
                })),
            });
        }
        let public = to_string(&summary).unwrap();
        assert!(public.contains(r#""uncertain":2"#));
        let error = summary
            .finish(Err(WorkflowError::ProductionChanged))
            .unwrap_err();
        assert!(
            matches!(&error, WorkflowError::Uncertain(RepairFailures { source: Some(first), .. })
            if matches!(first.as_ref(), WorkflowError::ProductionChanged))
        );
        for hash in entries.keys() {
            assert!(error.to_string().contains(hash.as_str()));
            assert!(!public.contains(hash.as_str()));
        }
    }
}
