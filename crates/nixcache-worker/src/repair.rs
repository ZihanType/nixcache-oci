//! 仅独立受信作业能提交重新核实的缺失。Worker 不持有 GHCR 凭据或归档正文。
use nixcache_core::{
    IndexEntry, NarDigest,
    metadata::{
        ArchiveProof, Private,
        RecoveredOperation::{Check, Missing, Next, Release as Reopen},
        RecoveredRequest,
        RepairOperation::{ClaimRetry, Isolate, Release},
        RepairRequest, SnapshotRetry, verified_content,
    },
};
use serde::Deserialize;
use serde_json::{from_slice, from_str, to_string};
use worker::{Date, Request, Response};

use super::{
    Failure::{self, Conflict, Denied, Service},
    meter::RequestEnv as Env,
    oidc,
    verification::{RETRY_WINDOW, check as check_snapshot},
};

pub(super) async fn retries(req: &Request, env: &Env, bytes: &[u8]) -> Result<Response, Failure> {
    let identity = from_slice(bytes).map_err(|_| Denied)?;
    oidc::authorize_repair(req, env, &identity, bytes, "workflow_run").await?;
    let now = (Date::now().as_millis() / 1000) as i64;
    let ready = env.d1("DB")?.prepare(
        "SELECT run_id AS run, retry_source AS attempt, run_attempt AS round, frozen_at AS frozenAt
         FROM verification_snapshots s
         WHERE status = 'frozen' AND retry_source IS NOT NULL AND retry_claimed_at IS NULL
           AND frozen_at > ?1 AND frozen_at <= ?2
           AND NOT EXISTS (SELECT 1 FROM archive_faults f
                           WHERE f.source_run = s.run_id AND f.snapshot_round = s.run_attempt)
         ORDER BY frozen_at",
    ).bind(&[
        ((now - RETRY_WINDOW) as f64).into(),
        (now as f64).into(),
    ])?.all().await?.results::<SnapshotRetry>()?;
    Ok(Response::from_json(&ready)?)
}

// 只处理恢复时已重新核实的清单故障。按摘要取代表条目，所有写入都再次匹配现行版本和完整签名条目。
pub(super) async fn recovered(req: &Request, env: &Env, bytes: &[u8]) -> Result<Response, Failure> {
    let body: RecoveredRequest = from_slice(bytes).map_err(|_| Denied)?;
    oidc::authorize_repair(req, env, &body.identity, bytes, "workflow_dispatch").await?;
    let db = env.d1("DB")?;
    let key = env.var("NIXCACHE_PUBLIC_KEY")?.to_string();
    let (query, returning, proof) = match body.operation {
        Next { after } => {
            #[derive(Deserialize)]
            struct Row {
                entry: String,
                manifest_digest: NarDigest,
                version: u64,
            }
            let row = db.prepare(
                "SELECT p.entry, p.manifest_digest, c.version
                 FROM archive_faults f JOIN upload_ledger l USING(digest)
                 JOIN production_index p USING(store_hash) JOIN index_changes c USING(store_hash)
                 WHERE f.recovered AND f.manifest_missing AND NOT f.blob_missing AND f.digest > ?1
                   AND f.digest = p.entry ->> '$.nar_digest' AND p.manifest_digest = f.manifest_digest
                   AND f.compressed_size = p.entry ->> '$.narinfo_meta.file_size'
                 ORDER BY f.digest, p.store_hash LIMIT 1"
            ).bind(&[after.as_ref().map_or("", NarDigest::as_str).into()])?
                .first::<Row>(None).await?;
            let proof = row
                .map(|row| {
                    let entry = from_str(&row.entry).map_err(|_| Service)?;
                    verified_content(&entry, &key).ok_or(Service)?;
                    Ok::<_, Failure>(ArchiveProof {
                        archive: Private {
                            entry: Box::new(entry),
                            manifest_digest: row.manifest_digest,
                        },
                        version: row.version,
                    })
                })
                .transpose()?;
            return Ok(Response::from_json(&proof)?);
        }
        Check(proof) => ("SELECT digest FROM archive_faults", "", proof),
        Missing(proof) => (
            "UPDATE archive_faults SET blob_missing = 1",
            " RETURNING digest",
            proof,
        ),
        Reopen(proof) => ("DELETE FROM archive_faults", " RETURNING digest", proof),
    };
    let entry = proof.archive.entry;
    let (hash, _) = verified_content(&entry, &key).ok_or(Denied)?;
    let sql = format!(
        "{query}
        WHERE recovered AND manifest_missing AND NOT blob_missing AND digest = ?1
          AND manifest_digest = ?2 AND compressed_size = ?3
          AND EXISTS (
              SELECT 1 FROM production_index p JOIN upload_ledger l USING(store_hash)
              JOIN index_changes c USING(store_hash) JOIN archives a ON a.digest = l.digest
              WHERE p.store_hash = ?4 AND p.entry = ?5 AND c.version = ?6 AND l.digest = ?1
                AND p.manifest_digest = ?2 AND a.manifest_digest = ?2 AND a.compressed_size = ?3
          ){returning}"
    );
    let matched = db
        .prepare(&sql)
        .bind(&[
            entry.nar_digest.as_str().into(),
            proof.archive.manifest_digest.as_str().into(),
            entry
                .narinfo_meta
                .file_size
                .ok_or(Denied)?
                .to_string()
                .into(),
            hash.as_str().into(),
            to_string(&entry).map_err(|_| Service)?.into(),
            proof.version.to_string().into(),
        ])?
        .first::<String>(Some("digest"))
        .await?;
    Ok(Response::from_json(&matched.is_some())?)
}

pub(super) async fn handle(req: &Request, env: &Env, bytes: &[u8]) -> Result<Response, Failure> {
    let body: RepairRequest = from_slice(bytes).map_err(|_| Denied)?;
    oidc::authorize_repair(req, env, &body.identity, bytes, "workflow_run").await?;
    let report = body.report;
    let source = &report.source;
    let id = &source.identity;
    if id.repo != body.identity.repo || id.run_id == body.identity.run_id {
        return Err(Denied);
    }
    oidc::check_source(env, id)?;
    if check_snapshot(env, source, false).await? != report.frozen_at {
        return Err(Conflict);
    }
    let entry = report.archive.entry;
    let key = env.var("NIXCACHE_PUBLIC_KEY")?.to_string();
    let (hash, _) = verified_content(&entry, &key).ok_or(Denied)?;
    let db = env.d1("DB")?;
    let size = entry.narinfo_meta.file_size.ok_or(Denied)?.to_string();
    let current = db
        .prepare(
            "SELECT p.entry FROM production_index p JOIN upload_ledger l USING(store_hash)
         JOIN archives a ON a.digest = l.digest
         WHERE p.store_hash = ?1 AND a.digest = ?2 AND a.compressed_size = ?3
           AND p.manifest_digest = ?4 AND a.manifest_digest = ?4",
        )
        .bind(&[
            hash.as_str().into(),
            entry.nar_digest.as_str().into(),
            size.as_str().into(),
            report.archive.manifest_digest.as_str().into(),
        ])?
        .first::<String>(Some("entry"))
        .await?;
    let Some(raw) = current else {
        return Ok(Response::from_json(&false)?);
    };
    if from_str::<IndexEntry>(&raw).map_err(|_| Service)? != *entry {
        return Ok(Response::from_json(&false)?);
    }
    if matches!(report.operation, ClaimRetry) {
        // 领取后即使通知丢失或复验再次失败也不自动重发。不能拿别的验收尝试替换故障原件。
        let now = (Date::now().as_millis() / 1000) as i64;
        let claimed = db
            .prepare(
                "UPDATE verification_snapshots SET retry_claimed_at = ?1
             WHERE run_id = ?2 AND run_attempt = ?3 AND digest = ?4 AND frozen_at = ?5
               AND status = 'frozen' AND retry_source = ?6 AND retry_claimed_at IS NULL
               AND frozen_at > ?7 AND frozen_at <= ?1
               AND NOT EXISTS (SELECT 1 FROM archive_faults
                               WHERE source_run = ?2 AND snapshot_round = ?3)
             RETURNING retry_claimed_at",
            )
            .bind(&[
                (now as f64).into(),
                id.run_id.as_str().into(),
                source.round.to_string().into(),
                source.digest.as_str().into(),
                report.frozen_at.to_string().into(),
                id.run_attempt.as_str().into(),
                ((now - RETRY_WINDOW) as f64).into(),
            ])?
            .first::<i64>(Some("retry_claimed_at"))
            .await?;
        return Ok(Response::from_json(&claimed.is_some())?);
    }

    // 复核需要看到仍在隔离中的条目。解除时再次限定原冻结记录、故障来源和当前路径身份，
    // 防止旧报告或不同压缩版本解除其他故障。级联删除只开放已无缺口的路径。
    if matches!(report.operation, Release) {
        let removed = db.prepare(
            "DELETE FROM archive_faults
             WHERE digest = ?1 AND manifest_digest = ?2 AND compressed_size = ?3
               AND source_run = ?4 AND snapshot_round = ?5
               AND snapshot_digest = ?6 AND frozen_at = ?7
               AND EXISTS (
                   SELECT 1 FROM production_index p JOIN upload_ledger l USING(store_hash)
                   WHERE p.store_hash = ?8 AND p.entry = ?9 AND p.manifest_digest = ?2 AND l.digest = ?1
               ) AND EXISTS (
                   SELECT 1 FROM verification_snapshots
                   WHERE run_id = ?4 AND run_attempt = ?5 AND digest = ?6 AND frozen_at = ?7 AND status = 'frozen'
               ) RETURNING digest",
        ).bind(&[
            entry.nar_digest.as_str().into(),
            report.archive.manifest_digest.as_str().into(),
            size.as_str().into(),
            id.run_id.as_str().into(),
            source.round.to_string().into(),
            source.digest.as_str().into(),
            report.frozen_at.to_string().into(),
            hash.as_str().into(),
            raw.into(),
        ])?.first::<String>(Some("digest")).await?;
        return Ok(Response::from_json(&removed.is_some())?);
    }
    let Isolate {
        blob_missing,
        manifest_missing,
    } = report.operation
    else {
        return Ok(Response::from_json(&true)?);
    };
    if !blob_missing && !manifest_missing {
        return Err(Denied);
    }
    // 只有原来源在有效窗口内重新核实同一归档，才能把清单故障升级为正文缺失。
    // 保留初次隔离的时间、清单证据和索引版本，重复报告不产生写入。
    let inserted = db
        .prepare(
            "INSERT INTO archive_faults
         (digest, manifest_digest, compressed_size, blob_missing, manifest_missing,
          source_run, source_attempt, snapshot_round, snapshot_digest, frozen_at)
         SELECT a.digest, a.manifest_digest, a.compressed_size, ?1, ?2,
                s.run_id, ?3, s.run_attempt, s.digest, s.frozen_at
         FROM production_index p JOIN upload_ledger l USING(store_hash)
         JOIN archives a ON a.digest = l.digest
         JOIN verification_snapshots s ON s.run_id = ?4 AND s.run_attempt = ?5
         WHERE p.store_hash = ?6 AND p.entry = ?7 AND a.digest = ?8
           AND a.manifest_digest = ?9 AND p.manifest_digest = ?9 AND a.compressed_size = ?10
           AND s.digest = ?11 AND s.frozen_at = ?12 AND s.status = 'frozen'
         ON CONFLICT(digest) DO UPDATE SET blob_missing = 1
         WHERE excluded.blob_missing AND NOT archive_faults.blob_missing
           AND archive_faults.manifest_digest = excluded.manifest_digest
           AND archive_faults.compressed_size = excluded.compressed_size
           AND archive_faults.source_run = excluded.source_run
           AND archive_faults.source_attempt = excluded.source_attempt
           AND archive_faults.snapshot_round = excluded.snapshot_round
           AND archive_faults.snapshot_digest = excluded.snapshot_digest
           AND archive_faults.frozen_at = excluded.frozen_at
         RETURNING digest",
        )
        .bind(&[
            i32::from(blob_missing).into(),
            i32::from(manifest_missing).into(),
            id.run_attempt.as_str().into(),
            id.run_id.as_str().into(),
            source.round.to_string().into(),
            hash.as_str().into(),
            raw.into(),
            entry.nar_digest.as_str().into(),
            report.archive.manifest_digest.as_str().into(),
            size.as_str().into(),
            source.digest.as_str().into(),
            report.frozen_at.to_string().into(),
        ])?
        .first::<String>(Some("digest"))
        .await?;
    Ok(Response::from_json(&inserted.is_some())?)
}
