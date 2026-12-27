//! 只接受受信作业已经核实归档的条目。发布事务按路径哈希串行裁定。
use nixcache_core::{
    NarDigest, StoreHash,
    metadata::{
        BuildIdentity, ConflictDiagnostic, LookupRequest, PrepareRequest, PublishRequest,
        Published, verified_content,
    },
};
use serde::Deserialize;
use serde_json::{from_str, to_string};
use worker::{D1Database, D1PreparedStatement, Env, Response};

use super::Failure::{self, Denied, Service};

#[derive(Deserialize)]
struct Row {
    entry: String,
    manifest_digest: NarDigest,
    retained_at: i64,
    retain_until: i64,
}

impl Row {
    fn published(self) -> Result<Published, Failure> {
        Ok(Published {
            entry: from_str(&self.entry).map_err(|_| Service)?,
            manifest_digest: self.manifest_digest,
            retained_at: self.retained_at,
            retain_until: self.retain_until,
        })
    }
}

fn lookup(db: &D1Database, hash: &StoreHash) -> Result<D1PreparedStatement, Failure> {
    Ok(db
        .prepare(
            "SELECT entry, manifest_digest, retained_at, retain_until
         FROM production_index JOIN upload_ledger USING (store_hash)
         WHERE store_hash = ?",
        )
        .bind(&[hash.as_str().into()])?)
}

pub(super) async fn lookup_one(env: &Env, request: LookupRequest) -> Result<Response, Failure> {
    let db = env.d1("DB")?;
    let row = lookup(&db, &request.store_hash)?.first::<Row>(None).await?;
    Ok(Response::from_json(&row.map(Row::published).transpose()?)?)
}

fn operation(
    db: &D1Database,
    identity: &BuildIdentity,
    hash: &StoreHash,
    fingerprint: &str,
    conflicts_only: bool,
) -> Result<D1PreparedStatement, Failure> {
    // 写入和读取处于同一 D1 batch，失败的竞争者只记录诊断，不能覆盖先前版本。
    Ok(db
        .prepare(
            "INSERT INTO publication_operations
            (run_id, run_attempt, store_hash, content_id, accepted, submitted)
         SELECT ?1, ?2, ?3, ?4,
                CASE WHEN fingerprint != ?5 THEN fingerprint END,
                CASE WHEN fingerprint != ?5 THEN ?5 END
         FROM production_index WHERE store_hash = ?3 AND (NOT ?6 OR fingerprint != ?5)
         ON CONFLICT DO NOTHING",
        )
        .bind(&[
            identity.run_id.as_str().into(),
            identity.run_attempt.as_str().into(),
            hash.as_str().into(),
            BuildIdentity::input_hash(fingerprint.as_bytes())
                .as_str()
                .into(),
            fingerprint.into(),
            i32::from(conflicts_only).into(),
        ])?)
}

pub(super) async fn prepare(env: &Env, request: PrepareRequest) -> Result<Response, Failure> {
    let key = env.var("NIXCACHE_PUBLIC_KEY")?.to_string();
    if key.is_empty() || key != request.public_key {
        return Err(Denied);
    }
    let db = env.d1("DB")?;
    let hash = &request.store_hash;
    let results = db
        .batch(vec![
            operation(&db, &request.identity, hash, &request.fingerprint, true)?,
            lookup(&db, hash)?,
        ])
        .await?;
    if results.iter().any(|result| !result.success()) {
        return Err(Service);
    }
    let row = results.last().ok_or(Service)?.results::<Row>()?.pop();
    let stored = row.map(Row::published).transpose()?;
    if let Some(existing) = &stored
        && verified_content(&existing.entry, &key).ok_or(Service)?.1 != request.fingerprint
    {
        return Ok(Response::error("Conflict", 409)?);
    }
    Ok(Response::from_json(&stored)?)
}

pub(super) async fn status(env: &Env, identity: BuildIdentity) -> Result<Response, Failure> {
    // 只取本轮的诊断样本。单个指纹可包含大型引用集合，限制单次返回最多 16 组。
    let result = env
        .d1("DB")?
        .prepare(
            "SELECT accepted, submitted FROM publication_operations
         WHERE run_id = ? AND run_attempt = ? AND accepted IS NOT NULL LIMIT 16",
        )
        .bind(&[
            identity.run_id.as_str().into(),
            identity.run_attempt.as_str().into(),
        ])?
        .all()
        .await?;
    if !result.success() {
        return Err(Service);
    }
    Ok(Response::from_json(
        &result.results::<ConflictDiagnostic>()?,
    )?)
}

pub(super) async fn publish(env: &Env, request: PublishRequest) -> Result<Response, Failure> {
    let key = env.var("NIXCACHE_PUBLIC_KEY")?.to_string();
    let (hash, fingerprint) = verified_content(&request.entry, &key).ok_or(Denied)?;
    let entry = to_string(&request.entry).map_err(|_| Service)?;
    let db = env.d1("DB")?;
    // 依赖查找必须在插入语句内，引用同时匹配完整路径，允许自引用。
    let insert = db
        .prepare(
            "INSERT INTO production_index
            (store_hash, entry, fingerprint, run_id, run_attempt, manifest_digest)
         SELECT ?1, json_set(?2, '$.added', strftime('%Y-%m-%dT%H:%M:%SZ', 'now')), ?3, ?4, ?5, ?6
         WHERE NOT EXISTS (
             SELECT 1 FROM json_each(?2, '$.narinfo_meta.references') AS ref
             WHERE '/nix/store/' || ref.value != ?2 ->> '$.narinfo_meta.store_path'
               AND NOT EXISTS (
                   SELECT 1 FROM production_index
                   WHERE store_hash = substr(ref.value, 1, 32)
                   AND entry ->> '$.narinfo_meta.store_path' = '/nix/store/' || ref.value
               )
         ) AND NOT EXISTS (
             SELECT 1 FROM publication_operations
             WHERE run_id = ?4 AND run_attempt = ?5 AND store_hash = ?1 AND content_id = ?7
         ) ON CONFLICT(store_hash) DO NOTHING",
        )
        .bind(&[
            hash.as_str().into(),
            entry.as_str().into(),
            fingerprint.as_str().into(),
            request.identity.run_id.as_str().into(),
            request.identity.run_attempt.as_str().into(),
            request.manifest_digest.as_str().into(),
            BuildIdentity::input_hash(fingerprint.as_bytes())
                .as_str()
                .into(),
        ])?;
    let results = db
        .batch(vec![
            insert,
            operation(&db, &request.identity, &hash, &fingerprint, false)?,
            lookup(&db, &hash)?,
        ])
        .await?;
    if results.iter().any(|result| !result.success()) {
        return Err(Service);
    }
    let Some(row) = results.last().ok_or(Service)?.results::<Row>()?.pop() else {
        return Ok(Response::error("Missing dependency", 424)?);
    };
    let stored = row.published()?;
    if verified_content(&stored.entry, &key).ok_or(Service)?.1 != fingerprint {
        return Ok(Response::error("Conflict", 409)?);
    }
    Ok(Response::from_json(&stored)?)
}
