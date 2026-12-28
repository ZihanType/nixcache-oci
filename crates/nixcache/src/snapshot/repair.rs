//! 诊断只能选择需要复核的归档。授权来自当前修复作业，归档身份来自核实后的原始快照。
use std::{collections::HashMap, path::Path};

use nixcache_core::{
    IndexEntry, NarDigest,
    metadata::{
        ArchiveProof, BuildIdentity, Private, RecoveredOperation as Recheck,
        RepairOperation::{Check, ClaimRetry, Isolate, Release},
        RepairReport, SnapshotRequest, verified_content,
    },
};
use nixcache_ghcr::{OciClient, ReqwestTransport};
use serde::Serialize;
use serde_json::{from_slice, to_string};

use super::{
    AuthTokenArgs, Env, Evidence, ManagedArchive, Materials, OciTargetArgs, Result,
    archives::verify_uploaded,
    check_private_package,
    checks::{
        Status::{self, *},
        classify, download_status,
    },
    create_tokio_reqwest_client, trust,
};
use crate::{
    artifact::{Purpose, open_repair},
    metadata::MaintenanceClient,
};

#[derive(Default, Serialize)]
struct Summary {
    retry: bool,
    isolated: usize,
    released: usize,
    restored: usize,
    skipped: usize,
    authentication: usize,
    timeout: usize,
    transient: usize,
    conflict: usize,
}

type Registry = OciClient<ReqwestTransport>;

impl Summary {
    async fn inspect(
        &mut self,
        oci: &Registry,
        entry: &IndexEntry,
        expected: &ManagedArchive,
    ) -> Option<(Status, Status)> {
        let (head, manifest) = expected.inspect(oci, &entry.nar_digest).await;
        if self.uncertain(head) | self.uncertain(manifest) {
            return None;
        }
        // 复核压缩与原始内容。HEAD 和实际下载结果必须一致。
        let body = match verify_uploaded(oci, entry).await {
            Ok(_) => Present,
            Err(error) => download_status(&error),
        };
        if self.uncertain(body) {
            return None;
        }
        if head != body {
            self.transient += 1;
            return None;
        }
        Some((body, manifest))
    }

    async fn restore(
        &mut self,
        oci: &Registry,
        digest: &NarDigest,
        expected: &ManagedArchive,
    ) -> bool {
        match oci
            .retention()
            .restore_manifest(digest, expected.compressed_size, &expected.manifest_digest)
            .await
        {
            Ok(created) => {
                self.restored += usize::from(created);
                true
            }
            Err(error) => {
                self.uncertain(classify(&error));
                false
            }
        }
    }

    fn finish(self) -> Result<()> {
        println!("{}", to_string(&self)?);
        if self.authentication + self.timeout + self.transient + self.conflict > 0 {
            return Err("归档复核未全部通过".into());
        }
        Ok(())
    }

    fn uncertain(&mut self, status: Status) -> bool {
        match status {
            Present | Missing => return false,
            Authentication => self.authentication += 1,
            Timeout => self.timeout += 1,
            Transient => self.transient += 1,
            Conflict => self.conflict += 1,
        }
        true
    }
}

pub(super) async fn confirm(
    input: &Path,
    diagnostics: &Path,
    run: u64,
    attempt: u64,
    claim_retry: bool,
    auth: AuthTokenArgs,
) -> Result<()> {
    let evidence: Evidence = from_slice(&open_repair(
        diagnostics,
        Purpose::Diagnostic,
        run,
        attempt,
    )?)?;
    if evidence.run != run || evidence.round == 0 || evidence.round > attempt {
        return Err("诊断来源不符".into());
    }
    let raw = open_repair(input, Purpose::Snapshot, run, evidence.round)?;
    let materials: Materials = from_slice(&raw)?;
    let round = &materials.round;
    let identity = BuildIdentity {
        repo: round.repo.clone(),
        run_id: run.to_string(),
        run_attempt: attempt.to_string(),
        input_hash: BuildIdentity::input_hash(round.input.as_bytes()),
        source_ref: materials.source_ref.clone(),
    };
    let renewed_at = materials.prepared.frozen_at;
    let snapshot = materials.check(Some(&evidence)).await?;
    if evidence.repo != snapshot.evidence.repo
        || evidence.level != snapshot.evidence.level
        || evidence.faults.is_empty()
        || evidence
            .faults
            .iter()
            .any(|(digest, fault)| snapshot.archives.get(digest) != Some(&fault.expected))
    {
        return Err("诊断归档与原快照不符".into());
    }
    let target = OciTargetArgs {
        repo: Env::get("NIXCACHE_REPO"),
    };
    let (repo, registry, credentials) = target.authenticated(&auth).await?;
    let oci = create_tokio_reqwest_client(
        &registry,
        &repo,
        credentials,
        !claim_retry,
        Default::default(),
    )?;
    check_private_package(&oci).await?;
    let client = MaintenanceClient::new(&evidence.repo)?;
    let mut summary = Summary::default();
    let mut claim = None;
    let mut remaining = evidence.faults.len();
    // 快照已经按摘要核对跨平台归档的一致性。只为故障项保留一个代表条目。
    let mut originals = HashMap::with_capacity(remaining);
    for stored in snapshot
        .submissions
        .iter()
        .flat_map(|s| s.capture.private.values())
    {
        let digest = &stored.entry.nar_digest;
        if evidence.faults.contains_key(digest) {
            originals.entry(digest).or_insert(stored);
        }
    }
    for (digest, fault) in evidence.faults {
        // 写入必须有明确的原缺失依据。只读领取需重查全部故障，包括原先状态不明的归档。
        if !claim_retry
            && !matches!(
                (fault.blob, fault.manifest),
                (Missing, Missing | Present) | (Present, Missing)
            )
        {
            continue;
        }
        let stored = originals.get(&digest).ok_or("缺少原始归档")?;
        let expected = &fault.expected;
        let report = |operation| RepairReport {
            source: SnapshotRequest {
                identity: identity.clone(),
                round: evidence.round,
                digest: evidence.snapshot_digest.clone(),
                renewed_at,
            },
            frozen_at: evidence.frozen_at,
            archive: Private {
                entry: Box::new(stored.entry.clone()),
                manifest_digest: expected.manifest_digest.clone(),
            },
            operation,
        };
        if !client.repair(report(Check)).await? {
            summary.skipped += 1;
            continue;
        }
        let Some((body, manifest)) = summary.inspect(&oci, &stored.entry, expected).await else {
            continue;
        };
        if claim_retry {
            if body == Present && manifest == Present {
                remaining -= 1;
                claim = Some(report(ClaimRetry));
            }
            continue;
        }
        if body == Present && manifest == Missing && fault.manifest != Missing {
            // 原诊断只有正文缺失，不能据此写入其他清单。
            summary.skipped += 1;
            continue;
        }
        if body == Missing || manifest == Missing {
            let isolated = client
                .repair(report(Isolate {
                    blob_missing: body == Missing,
                    manifest_missing: manifest == Missing,
                }))
                .await?;
            if isolated {
                summary.isolated += 1;
            }
            // 正文缺失须由后续受信构建补传。重复隔离和当前条目已变化都返回 false，
            // 后者不能授权写入，故重交时再次核对现行记录和原冻结窗口。
            if body == Missing || (!isolated && !client.repair(report(Check)).await?) {
                summary.skipped += usize::from(!isolated);
                continue;
            }
            if !summary.restore(&oci, &digest, expected).await {
                continue;
            }
        }
        // 原受控清单、压缩正文和原始 NAR 都已核实，其他仍未修复的依赖继续隔离。
        if client.repair(report(Release)).await? {
            summary.released += 1;
        } else {
            summary.skipped += 1;
        }
    }
    if remaining == 0
        && let Some(request) = claim
    {
        summary.retry = client.repair(request).await?;
    }
    summary.finish()
}

/// 维护结束后重新领取现行故障。旧快照不再授权，正文缺失仅交给后续图内构建。
pub(super) async fn recovered(auth: AuthTokenArgs) -> Result<()> {
    let target = OciTargetArgs {
        repo: Env::get("NIXCACHE_REPO"),
    };
    let client = MaintenanceClient::new(target.repo.as_deref().ok_or("缺少目标仓库")?)?;
    let key = trust(None).await?;
    let (repo, registry, credentials) = target.authenticated(&auth).await?;
    let oci = create_tokio_reqwest_client(&registry, &repo, credentials, true, Default::default())?;
    check_private_package(&oci).await?;
    let mut summary = Summary::default();
    let mut after = None;
    while let Some(proof) = client
        .recovered::<Option<ArchiveProof>>(Recheck::Next { after })
        .await?
    {
        let entry = &proof.archive.entry;
        verified_content(entry, &key).ok_or("灾备归档签名不符")?;
        let digest = &entry.nar_digest;
        after = Some(digest.clone());
        let expected = ManagedArchive {
            compressed_size: entry.narinfo_meta.file_size.ok_or("缺少归档大小")?,
            manifest_digest: proof.archive.manifest_digest.clone(),
        };
        let Some((body, manifest)) = summary.inspect(&oci, entry, &expected).await else {
            continue;
        };
        if body == Missing {
            let upgraded: bool = client.recovered(Recheck::Missing(proof)).await?;
            summary.isolated += usize::from(upgraded);
            continue;
        }
        if manifest == Missing {
            if !client
                .recovered::<bool>(Recheck::Check(proof.clone()))
                .await?
            {
                summary.skipped += 1;
                continue;
            }
            if !summary.restore(&oci, digest, &expected).await {
                continue;
            }
        }
        let released: bool = client.recovered(Recheck::Release(proof)).await?;
        summary.released += usize::from(released);
        summary.skipped += usize::from(!released);
    }
    summary.finish()
}
