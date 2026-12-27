//! 互斥工作流持锁期间分页读取，任何缺少账本或归档描述的生产条目都会使备份失败。
use std::collections::{BTreeMap, BTreeSet};

use nixcache_core::{
    NarDigest, StoreHash,
    backup::{BackupPage, BackupRequest, Saved},
    metadata::{OfficialEvidence, Published},
};
use serde::Deserialize;
use serde_json::{from_slice, from_str};
use worker::{Request, Response};

use super::{
    Failure::{self, Denied, Service},
    MAX_ENTRIES,
    meter::RequestEnv as Env,
    oidc,
};

#[derive(Deserialize)]
struct Row {
    store_hash: StoreHash,
    entry: String,
    run_id: Option<String>,
    run_attempt: Option<String>,
    manifest_digest: Option<NarDigest>,
    retained_at: Option<i64>,
    retain_until: Option<i64>,
    private_entry: u8,
    isolated: u8,
    fault: Option<String>,
}

impl Row {
    fn saved(self) -> Result<(StoreHash, Saved), Failure> {
        let saved = if self.private_entry == 1 {
            Saved::Private {
                published: Box::new(Published {
                    entry: from_str(&self.entry).map_err(|_| Service)?,
                    manifest_digest: self.manifest_digest.ok_or(Service)?,
                    retained_at: self.retained_at.ok_or(Service)?,
                    retain_until: self.retain_until.ok_or(Service)?,
                }),
                run_id: self.run_id.ok_or(Service)?,
                run_attempt: self.run_attempt.ok_or(Service)?,
            }
        } else {
            #[derive(Deserialize)]
            struct Official {
                narinfo_meta: OfficialEvidence,
            }
            Saved::Official {
                narinfo_meta: from_str::<Official>(&self.entry)
                    .map_err(|_| Service)?
                    .narinfo_meta,
            }
        };
        Ok((self.store_hash, saved))
    }
}

pub(super) async fn page(env: &Env, after: Option<StoreHash>) -> Result<Response, Failure> {
    let db = env.d1("DB")?;
    let total = if after.is_none() {
        Some(db.prepare("SELECT (SELECT count(*) FROM production_index) + (SELECT count(*) FROM official_substitutes) AS n")
            .first::<u64>(Some("n")).await?.ok_or(Service)?)
    } else {
        None
    };
    let result = db
        .prepare(
            "WITH page AS (
         SELECT p.store_hash, p.entry, p.run_id, p.run_attempt, a.manifest_digest,
                l.retained_at, l.retain_until, 1 AS private_entry
         FROM production_index p LEFT JOIN upload_ledger l USING(store_hash)
         LEFT JOIN archives a ON a.digest = l.digest AND a.digest = p.entry ->> '$.nar_digest'
             AND a.compressed_size = p.entry ->> '$.narinfo_meta.file_size'
             AND a.manifest_digest = p.manifest_digest
         WHERE p.store_hash > ?1
         UNION ALL
         SELECT store_hash, entry, NULL, NULL, NULL, NULL, NULL, 0
         FROM official_substitutes WHERE store_hash > ?1
         ORDER BY 1 LIMIT ?2)
         SELECT p.*, EXISTS(SELECT 1 FROM isolated_paths WHERE store_hash = p.store_hash) AS isolated,
             CASE WHEN f.digest IS NOT NULL THEN json_object(
                 'blob_missing', json(iif(f.blob_missing, 'true', 'false')),
                 'manifest_missing', json(iif(f.manifest_missing, 'true', 'false')),
                 'confirmed_at', f.confirmed_at,
                 'snapshot', CASE WHEN f.source_run != 'recovery' THEN json_object('run', f.source_run, 'attempt', f.source_attempt,
                    'round', f.snapshot_round, 'digest', f.snapshot_digest, 'frozen_at', f.frozen_at) END
             ) END AS fault
         FROM page p LEFT JOIN archive_faults f ON p.private_entry AND f.digest = p.entry ->> '$.nar_digest'
         ORDER BY p.store_hash",
        )
        .bind(&[
            after.as_deref().unwrap_or_default().into(),
            u32::from(MAX_ENTRIES).into(),
        ])?
        .all()
        .await?;
    if !result.success() {
        return Err(Service);
    }
    let mut entries = Vec::new();
    let mut isolated = BTreeSet::new();
    let mut faults = BTreeMap::new();
    for mut row in result.results::<Row>()? {
        if row.isolated != 0 {
            isolated.insert(row.store_hash.clone());
        }
        let fault = row.fault.take();
        let entry = row.saved()?;
        if let Some(fault) = fault {
            let Saved::Private { published, .. } = &entry.1 else {
                return Err(Service);
            };
            faults.insert(
                published.entry.nar_digest.clone(),
                from_str(&fault).map_err(|_| Service)?,
            );
        }
        entries.push(entry);
    }
    Ok(Response::from_json(&BackupPage {
        public_key: env.var("NIXCACHE_PUBLIC_KEY")?.to_string(),
        entries,
        isolated,
        faults,
        total,
    })?)
}

pub(super) async fn handle(req: &Request, env: &Env, bytes: &[u8]) -> Result<Response, Failure> {
    let body: BackupRequest = from_slice(bytes).map_err(|_| Denied)?;
    oidc::authorize_maintenance(req, env, &body.identity, "backup").await?;
    page(env, body.after).await
}
