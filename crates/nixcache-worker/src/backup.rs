//! 互斥工作流持锁期间分页读取，任何缺少账本或归档描述的生产条目都会使备份失败。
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
            "SELECT p.store_hash, p.entry, p.run_id, p.run_attempt, a.manifest_digest,
                l.retained_at, l.retain_until, 1 AS private_entry
         FROM production_index p LEFT JOIN upload_ledger l USING(store_hash)
         LEFT JOIN archives a ON a.digest = l.digest AND a.digest = p.entry ->> '$.nar_digest'
             AND a.compressed_size = p.entry ->> '$.narinfo_meta.file_size'
             AND a.manifest_digest = p.manifest_digest
         WHERE p.store_hash > ?1
         UNION ALL
         SELECT store_hash, entry, NULL, NULL, NULL, NULL, NULL, 0
         FROM official_substitutes WHERE store_hash > ?1
         ORDER BY 1 LIMIT ?2",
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
    let entries = result
        .results::<Row>()?
        .into_iter()
        .map(Row::saved)
        .collect::<Result<_, _>>()?;
    Ok(Response::from_json(&BackupPage {
        public_key: env.var("NIXCACHE_PUBLIC_KEY")?.to_string(),
        entries,
        total,
    })?)
}

pub(super) async fn handle(req: &Request, env: &Env, bytes: &[u8]) -> Result<Response, Failure> {
    let body: BackupRequest = from_slice(bytes).map_err(|_| Denied)?;
    oidc::authorize_maintenance(req, env, &body.identity, "backup").await?;
    page(env, body.after).await
}
