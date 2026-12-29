//! 验收诊断只决定复核范围。用原快照和当前生产索引双重核对写入依据。
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use nixcache_core::json::from_slice;
use nixcache_core::{
    IndexEntry, RunAttempt, RunId, StoreHash,
    metadata::SnapshotRetry,
    retention::{Isolation, Retry},
};
use nixcache_ghcr::{OciClient, ReqwestTransport};
use serde::Serialize;
use serde_json::to_string;

use super::{
    AuthTokenArgs, Diagnostic, ManagedArchive, OciTargetArgs, Result, Run, WorkflowError,
    archives::verify_uploaded,
    checks::{
        Status::{self, *},
        download_status,
    },
    create_tokio_reqwest_client,
};
use crate::{
    artifact::{Purpose, open_repair},
    init::check_scheduling,
    production::{Production, ProductionDraft, publication_time},
    round::restore_snapshot,
};

#[derive(Default, Serialize)]
struct Summary {
    retry: bool,
    isolated: usize,
    released: usize,
    restored: usize,
    skipped: usize,
    uncertain: usize,
}

type Registry = OciClient<ReqwestTransport>;

async fn connect(session: &Run<'_>, auth: AuthTokenArgs, write: bool) -> Result<Registry> {
    let target = OciTargetArgs::from_target(session.target.as_deref())?;
    let (repo, registry, credentials) = target.authenticated(&auth)?;
    let oci = create_tokio_reqwest_client(
        &registry,
        &repo,
        credentials,
        write,
        session.inputs.transport(),
    )?;
    check_scheduling(&oci).await?;
    Ok(oci)
}

async fn commit(oci: &Registry, production: ProductionDraft) -> Result<String> {
    let staged = production
        .stage(oci, HashSet::new(), publication_time())
        .await?;
    staged.commit(oci).await?;
    Ok(staged.digest().to_string())
}

fn expected(entry: &IndexEntry) -> Result<ManagedArchive> {
    Ok(ManagedArchive {
        compressed_size: entry
            .narinfo_meta
            .file_size
            .ok_or(WorkflowError::MissingSize)?,
        manifest_digest: entry
            .manifest
            .as_ref()
            .ok_or(WorkflowError::MissingPathManifest)?
            .digest
            .clone(),
    })
}

async fn inspect(oci: &Registry, entry: &IndexEntry, expected: &ManagedArchive) -> Result<Status> {
    let head = expected.blob(oci, &entry.nar_digest).await;
    if !matches!(head, Present | Missing | Conflict) {
        return Err(WorkflowError::ArchiveState);
    }
    let body = match verify_uploaded(oci, entry).await {
        Ok(_) => Present,
        Err(error) => download_status(&error),
    };
    match (head, body) {
        (Present, Present | Conflict) | (Conflict, Conflict) | (Missing, Missing) => Ok(body),
        _ => Err(WorkflowError::BodyState),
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
    let Diagnostic::Archives { evidence } = from_slice(&open_repair(
        session,
        diagnostics,
        Purpose::Diagnostic,
        run,
        attempt,
    )?)?
    else {
        return Err(WorkflowError::NotRepairable);
    };
    if evidence.run != run || evidence.round > attempt {
        return Err(WorkflowError::DiagnosticOrigin);
    }
    let raw = open_repair(session, input, Purpose::Snapshot, run, evidence.round)?;
    let snapshot = restore_snapshot(session, &raw, evidence.round, run, attempt)?;
    if evidence.snapshot_digest != snapshot.evidence.snapshot_digest
        || evidence.frozen_at != snapshot.evidence.frozen_at
    {
        return Err(WorkflowError::SnapshotIdentity);
    }
    if evidence.repo != snapshot.evidence.repo
        || evidence.level != snapshot.evidence.level
        || !evidence.repairable()
        || evidence
            .faults
            .iter()
            .any(|(digest, fault)| snapshot.archives.get(digest) != Some(&fault.expected))
    {
        return Err(WorkflowError::DiagnosticScope);
    }
    let oci = connect(session, auth, true).await?;
    let key = &snapshot.key;
    let frozen = Production::load(&oci, key, Some(snapshot.prepared().digest())).await?;
    snapshot.check_published(&frozen)?;
    let mut current = Production::load(&oci, key, None).await?.into_draft();
    let mut summary = Summary::default();
    let token = &evidence.snapshot_digest;
    let ticket = Retry {
        run,
        round: evidence.round,
        attempt,
        frozen_at: evidence.frozen_at.try_into()?,
        claimed: false,
    };
    if claim_retry && current.ledger.retries.get(token) != Some(&ticket) {
        println!("{}", to_string(&summary)?);
        return Ok(());
    }
    let old = current.ledger.isolated.clone();
    let mut affected = HashSet::new();
    let mut bodies = HashMap::new();
    for (hash, fault) in &evidence.faults {
        let original = frozen.entries.get(hash).ok_or(WorkflowError::MissingPath)?;
        if frozen.is_isolated(hash)
            || snapshot.prepared().selected().get(hash) != Some(original.as_ref())
            || expected(original)? != fault.expected
        {
            return Err(WorkflowError::FaultIdentity);
        }
        let Some(entry) = current
            .entries
            .get(hash)
            .filter(|entry| entry.manifest == original.manifest)
        else {
            summary.skipped += 1;
            continue;
        };
        if !claim_retry
            && !matches!(fault.blob, Missing | Conflict)
            && !matches!(fault.manifest, Missing | Conflict)
        {
            summary.skipped += 1;
            continue;
        }
        let manifest = fault
            .expected
            .manifest(&oci, hash, &entry.nar_digest, key)
            .await;
        let body = if let Some(status) = bodies.get(&entry.nar_digest) {
            *status
        } else {
            // 每个摘要单独复核。状态不明的正文及共享路径保留原状，不影响其他已核实的故障。
            let status = inspect(&oci, entry, &fault.expected).await.ok();
            bodies.insert(entry.nar_digest.clone(), status);
            status
        };
        let Some(body) = body else {
            summary.uncertain += 1;
            continue;
        };
        if claim_retry {
            if current.is_isolated(hash) || body != Present || manifest != Present {
                summary.skipped += 1;
            }
            continue;
        }
        if matches!(body, Missing | Conflict) && matches!(fault.blob, Missing | Conflict) {
            for (other, _) in current
                .entries
                .iter()
                .filter(|(_, e)| e.nar_digest == entry.nar_digest)
            {
                if !matches!(
                    current.ledger.isolated.get(other),
                    Some(Isolation::Conflict | Isolation::Dependency)
                ) {
                    current
                        .ledger
                        .isolated
                        .insert(other.clone(), Isolation::Archive);
                }
            }
        } else if body == Present
            && matches!(manifest, Missing | Conflict)
            && matches!(fault.manifest, Missing | Conflict)
        {
            current
                .ledger
                .isolated
                .entry(hash.clone())
                .or_insert(Isolation::Manifest);
            if manifest == Missing {
                affected.insert(hash.clone());
            }
        } else if body == Present && manifest == Present {
            affected.insert(hash.clone());
        } else {
            summary.uncertain += 1;
        }
    }
    if claim_retry {
        if summary.skipped == 0 && summary.uncertain == 0 && ticket.active(publication_time()) {
            current.ledger.retries.insert(
                token.clone(),
                Retry {
                    claimed: true,
                    ..ticket
                },
            );
            commit(&oci, current).await?;
            summary.retry = true;
        }
        return summary.finish();
    }
    if old != current.ledger.isolated {
        // 不重复登记已经领取过的轮次。重跑产生的新失败不授予第二次自动调度。
        current
            .ledger
            .retries
            .entry(token.clone())
            .or_insert(ticket);
        summary.isolated = current.ledger.isolated.len().saturating_sub(old.len());
        let digest = commit(&oci, current).await?;
        current = Production::load(&oci, key, None).await?.into_draft();
        if current.digest() != digest {
            return Err(WorkflowError::ProductionChanged);
        }
    }
    release(&oci, key, current, affected, &mut summary).await?;
    summary.finish()
}

impl Summary {
    fn finish(&self) -> Result<()> {
        println!("{}", to_string(self)?);
        if self.uncertain != 0 {
            return Err(WorkflowError::Uncertain);
        }
        Ok(())
    }
}

async fn release(
    oci: &Registry,
    key: &str,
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
        let expected = expected(entry)?;
        if inspect(oci, entry, &expected).await? != Present {
            continue;
        }
        summary.restored += usize::from(oci.paths().restore(entry, key).await?);
        current.ledger.isolated.remove(&hash);
        current.ledger.repaired.insert(hash);
        summary.released += 1;
    }
    if summary.released > 0 {
        current.verify_releases(oci).await?;
        commit(oci, current).await?;
    }
    Ok(())
}

pub(super) async fn recovered(session: &Run<'_>, auth: AuthTokenArgs) -> Result<()> {
    let oci = connect(session, auth, true).await?;
    let key = session.inputs.public_key()?.to_owned();
    let current = Production::load(&oci, &key, None).await?;
    let mut summary = Summary::default();
    let affected = current.ledger.isolated.keys().cloned().collect();
    release(&oci, &key, current.into_draft(), affected, &mut summary).await?;
    println!("{}", to_string(&summary)?);
    Ok(())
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
        .filter(|ticket| !ticket.claimed && ticket.active(now))
        .map(|ticket| SnapshotRetry {
            run: ticket.run,
            round: ticket.round,
            attempt: ticket.attempt,
            frozen_at: ticket.frozen_at,
        })
        .collect::<Vec<_>>();
    println!("{}", to_string(&plans)?);
    Ok(())
}
