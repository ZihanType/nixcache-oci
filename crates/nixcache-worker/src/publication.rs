//! 只接受受信作业已经核实归档的条目。发布事务按路径哈希串行裁定。
use nixcache_core::{
    NarDigest, StoreHash,
    metadata::{
        BATCH_LIMIT, BatchError, BatchItem, BatchResult, BuildIdentity, ConflictDiagnostic,
        Isolation, LookupRequest, OfficialEvidence, OfficialRequest, PrepareRequest,
        PublicationBatch, PublicationState, PublishRequest, Published, RenewRequest,
        verified_content,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{from_str, to_string};
use worker::{Date, Response, wasm_bindgen::JsValue};

use super::{
    Failure::{self, Denied, Service},
    meter::{Database, RequestEnv as Env, Statement},
};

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

fn lookup(db: &Database, hash: &StoreHash) -> Result<Statement, Failure> {
    Ok(db
        .prepare(
            "SELECT entry, manifest_digest, retained_at, retain_until
         FROM visible_index JOIN upload_ledger USING (store_hash)
         WHERE store_hash = ?",
        )
        .bind(&[hash.as_str().into()])?)
}

pub(super) async fn lookup_one(env: &Env, request: LookupRequest) -> Result<Response, Failure> {
    let db = env.d1("DB")?;
    let row = lookup(&db, &request.store_hash)?.first::<Row>(None).await?;
    Ok(Response::from_json(&row.map(Row::published).transpose()?)?)
}

pub(super) fn operation(
    db: &Database,
    identity: &BuildIdentity,
    hash: &StoreHash,
    fingerprint: &str,
    preparing: bool,
) -> Result<Statement, Failure> {
    // 写入和读取处于同一 D1 batch，失败的竞争者只记录诊断，不能覆盖先前版本。
    Ok(db
        .prepare(
            "INSERT INTO publication_operations
            (run_id, run_attempt, store_hash, content_id, accepted, submitted, private_version)
         SELECT ?1, ?2, ?3, ?4,
                CASE WHEN fingerprint != ?5 THEN fingerprint END,
                CASE WHEN fingerprint != ?5 THEN ?5 END,
                (SELECT version FROM index_changes WHERE store_hash = ?3)
         FROM (
             SELECT fingerprint FROM ready_publications WHERE store_hash = ?3
             UNION ALL
             SELECT fingerprint FROM pending_publications
             WHERE run_id = ?1 AND run_attempt = ?2 AND store_hash = ?3
          ) WHERE (fingerprint != ?5 OR (NOT ?6 AND NOT EXISTS (
             SELECT 1 FROM isolated_paths WHERE store_hash = ?3
         )) OR EXISTS (
             SELECT 1 FROM visible_index WHERE store_hash = ?3
         ))
            AND EXISTS (SELECT 1 FROM ci_rounds WHERE run_id = ?1 AND run_attempt = ?2 AND closed_at IS NULL)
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
            i32::from(preparing).into(),
        ])?)
}

#[derive(Deserialize, Serialize)]
pub(super) struct OfficialEntry {
    pub(super) narinfo_meta: OfficialEvidence,
}

#[derive(Deserialize)]
struct Decision {
    official: Option<String>,
    pending: Option<String>,
    closed_at: Option<i64>,
    isolation: Option<String>,
}

pub(super) fn isolation(
    raw: Option<String>,
    fingerprint: &str,
    key: &str,
) -> Result<Option<Isolation>, Failure> {
    let Some(raw) = raw else { return Ok(None) };
    let proof: Isolation = from_str(&raw).map_err(|_| Service)?;
    if proof.fingerprint != fingerprint {
        return Err(Failure::Conflict);
    }
    if let Some(stored) = &proof.archive
        && verified_content(&stored.entry, key).ok_or(Service)?.1 != fingerprint
    {
        return Err(Service);
    }
    Ok(Some(proof))
}

async fn submit(
    db: &Database,
    identity: &BuildIdentity,
    hash: &StoreHash,
    fingerprint: &str,
    key: &str,
    mut writes: Vec<Statement>,
) -> Result<PublicationState, Failure> {
    let preparing = writes.is_empty();
    writes.push(operation(db, identity, hash, fingerprint, preparing)?);
    writes.push(lookup(db, hash)?);
    writes.push(
        db.prepare(
            "SELECT closed_at, coalesce(
                 (SELECT entry FROM visible_official WHERE store_hash = ?3),
                 (SELECT entry FROM pending_publications WHERE run_id = ?1 AND run_attempt = ?2
                     AND store_hash = ?3 AND manifest_digest IS NULL)) AS official,
                 (SELECT fingerprint FROM pending_publications
                     WHERE run_id = ?1 AND run_attempt = ?2 AND store_hash = ?3) AS pending,
                 (SELECT evidence FROM publication_isolation WHERE store_hash = ?3) AS isolation
             FROM ci_rounds WHERE run_id = ?1 AND run_attempt = ?2",
        )
        .bind(&[
            identity.run_id.as_str().into(),
            identity.run_attempt.as_str().into(),
            hash.as_str().into(),
        ])?,
    );
    let mut results = db.batch(writes).await?;
    if results.iter().any(|result| !result.success()) {
        return Err(Service);
    }
    let decision = results
        .pop()
        .ok_or(Service)?
        .results::<Decision>()?
        .pop()
        .ok_or(Service)?;
    if decision.closed_at.is_some() {
        return Err(Denied);
    }
    let row = results.pop().ok_or(Service)?.results::<Row>()?.pop();
    let stored = row.map(Row::published).transpose()?;
    let official = decision
        .official
        .as_deref()
        .map(from_str::<OfficialEntry>)
        .transpose()
        .map_err(|_| Service)?
        .map(|entry| entry.narinfo_meta);
    let private_content = stored
        .as_ref()
        .map(|item| verified_content(&item.entry, key).ok_or(Service))
        .transpose()?;
    let official_content = official
        .as_ref()
        .map(|item| item.verify().ok_or(Service))
        .transpose()?;
    if decision
        .pending
        .as_deref()
        .is_some_and(|old| old != fingerprint)
        || private_content.is_some_and(|(_, old)| old != fingerprint)
        || official_content.is_some_and(|(_, old)| old != fingerprint)
    {
        return Err(Failure::Conflict);
    }
    let isolation = isolation(decision.isolation, fingerprint, key)?;
    let pending = decision.pending.is_some() || (!preparing && isolation.is_some());
    if !preparing && !pending && stored.is_none() && official.is_none() {
        return Err(Service);
    }
    Ok(PublicationState {
        published: stored,
        official,
        pending,
        isolation,
    })
}

pub(super) fn response(state: PublicationState) -> Result<Response, Failure> {
    Ok(Response::from_json(&state)?.with_status(if state.pending { 202 } else { 200 }))
}

pub(super) async fn prepare(
    env: &Env,
    request: PrepareRequest,
) -> Result<PublicationState, Failure> {
    let key = env.var("NIXCACHE_PUBLIC_KEY")?.to_string();
    if key.is_empty() || key != request.item.public_key {
        return Err(Denied);
    }
    submit(
        &env.d1("DB")?,
        &request.identity,
        &request.item.store_hash,
        &request.item.fingerprint,
        &key,
        vec![],
    )
    .await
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

pub(super) async fn publish(
    env: &Env,
    request: PublishRequest,
) -> Result<PublicationState, Failure> {
    let key = env.var("NIXCACHE_PUBLIC_KEY")?.to_string();
    let archive = request.item;
    let (hash, fingerprint) = verified_content(&archive.entry, &key).ok_or(Denied)?;
    let entry = to_string(&archive.entry).map_err(|_| Service)?;
    if let Some(restore) = archive.restore {
        let db = env.d1("DB")?;
        let id = &request.identity;
        let statement = if restore.original == archive.entry.nar_digest {
            db.prepare(include_str!("restore.sql"))
        } else {
            db.prepare(include_str!("replace.sql"))
        };
        let restore = statement.bind(&[
            restore.original.as_str().into(),
            archive.manifest_digest.as_str().into(),
            entry.into(),
            hash.as_str().into(),
            fingerprint.as_str().into(),
            restore.version.to_string().into(),
            id.run_id.as_str().into(),
            id.run_attempt.as_str().into(),
        ])?;
        let release = db.prepare(include_str!("release.sql")).bind(&[
            id.run_id.as_str().into(),
            id.run_attempt.as_str().into(),
            JsValue::NULL,
        ])?;
        return submit(&db, id, &hash, &fingerprint, &key, vec![restore, release]).await;
    }
    stage(
        env,
        &request.identity,
        &hash,
        &fingerprint,
        entry,
        Some(archive.manifest_digest),
    )
    .await
}

pub(super) async fn official(
    env: &Env,
    request: OfficialRequest,
) -> Result<PublicationState, Failure> {
    let (hash, fingerprint) = request.item.evidence.verify().ok_or(Denied)?;
    if fingerprint != request.item.fingerprint {
        // 已验签的官方内容与本地声明不一致。只保存冲突，不能让双方任一内容生效。
        let result = env
            .d1("DB")?
            .prepare(
                "INSERT INTO publication_operations
                     (run_id, run_attempt, store_hash, content_id, accepted, submitted)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6 FROM ci_rounds
                 WHERE run_id = ?1 AND run_attempt = ?2 AND closed_at IS NULL
                 ON CONFLICT DO NOTHING",
            )
            .bind(&[
                request.identity.run_id.as_str().into(),
                request.identity.run_attempt.as_str().into(),
                hash.as_str().into(),
                BuildIdentity::input_hash(request.item.fingerprint.as_bytes())
                    .as_str()
                    .into(),
                fingerprint.as_str().into(),
                request.item.fingerprint.as_str().into(),
            ])?
            .run()
            .await?;
        if !result.success() {
            return Err(Service);
        }
        return Err(Failure::Conflict);
    }
    let entry = to_string(&OfficialEntry {
        narinfo_meta: request.item.evidence,
    })
    .map_err(|_| Service)?;
    stage(env, &request.identity, &hash, &fingerprint, entry, None).await
}

async fn stage(
    env: &Env,
    identity: &BuildIdentity,
    hash: &StoreHash,
    fingerprint: &str,
    entry: String,
    manifest: Option<NarDigest>,
) -> Result<PublicationState, Failure> {
    let key = env.var("NIXCACHE_PUBLIC_KEY")?.to_string();
    let db = env.d1("DB")?;
    let values = [
        identity.run_id.as_str().into(),
        identity.run_attempt.as_str().into(),
        hash.as_str().into(),
        entry.as_str().into(),
        fingerprint.into(),
        manifest
            .as_ref()
            .map_or(JsValue::NULL, |digest| digest.as_str().into()),
        BuildIdentity::input_hash(fingerprint.as_bytes())
            .as_str()
            .into(),
    ];
    let direct = db.prepare(include_str!("direct.sql")).bind(&values)?;
    let pending = db
        .prepare(
            "INSERT INTO pending_publications
                (run_id, run_attempt, store_hash, entry, fingerprint, manifest_digest)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6
             WHERE EXISTS (SELECT 1 FROM ci_rounds WHERE run_id = ?1 AND run_attempt = ?2 AND closed_at IS NULL)
               AND NOT EXISTS (SELECT 1 FROM ready_publications WHERE store_hash = ?3)
               AND NOT EXISTS (
                   SELECT 1 FROM publication_operations
                   WHERE run_id = ?1 AND run_attempt = ?2 AND store_hash = ?3 AND content_id = ?7
               )
             ON CONFLICT DO NOTHING",
        )
        .bind(&values)?;
    let release = db.prepare(include_str!("release.sql")).bind(&values[..3])?;
    submit(
        &db,
        identity,
        hash,
        fingerprint,
        &key,
        vec![direct, pending, release],
    )
    .await
}

pub(super) enum Closure {
    Finish,
    Cancel,
}

pub(super) async fn close(
    env: &Env,
    identity: BuildIdentity,
    operation: Closure,
) -> Result<Response, Failure> {
    // 回执有效期以核对时 Worker 的 UTC 秒为准，重复关闭不刷新原关闭时间。
    let now = Date::now().as_millis() / 1000;
    let result = env
        .d1("DB")?
        .prepare(
            "UPDATE ci_rounds SET closed_at = coalesce(closed_at, ?4), cancelled = ?3
             WHERE run_id = ?1 AND run_attempt = ?2 AND renewed_at IS NULL
               AND (closed_at IS NULL OR cancelled < ?3)",
        )
        .bind(&[
            identity.run_id.as_str().into(),
            identity.run_attempt.as_str().into(),
            i32::from(matches!(operation, Closure::Cancel)).into(),
            (now as f64).into(),
        ])?
        .run()
        .await?;
    if !result.success() {
        return Err(Service);
    }
    Ok(Response::from_json(&now)?)
}

// 同一批只用一份短期身份。各项沿用单独的冲突诊断和生效事务，坏签名不能连累其他项。
pub(super) async fn batch(env: &Env, request: PublicationBatch) -> Result<Response, Failure> {
    if !(1..=BATCH_LIMIT).contains(&request.items.len()) {
        return Err(Denied);
    }
    let mut results: Vec<BatchResult> = Vec::with_capacity(request.items.len());
    for item in request.items {
        let identity = request.identity.clone();
        let result = match item {
            BatchItem::Private(item) => publish(env, PublishRequest { identity, item }).await,
            BatchItem::Official(item) => official(env, OfficialRequest { identity, item }).await,
        };
        results.push(result.map_err(|failure| match failure {
            Failure::Conflict => BatchError::Conflict,
            Denied => BatchError::Denied,
            Service => BatchError::Unavailable,
        }));
    }
    Ok(Response::from_json(&results)?)
}

fn carried_paths(request: &RenewRequest) -> Result<String, Failure> {
    let attempt = request
        .identity
        .run_attempt
        .parse::<u64>()
        .map_err(|_| Denied)?;
    if request.carried.keys().any(|n| *n == 0 || *n >= attempt) {
        return Err(Denied);
    }
    to_string(&request.carried).map_err(|_| Service)
}

pub(super) async fn registered(env: &Env, request: RenewRequest) -> Result<Response, Failure> {
    let paths = carried_paths(&request)?;
    let id = request.identity;
    // 只读预检每个平台。去重后比对全部私有路径，核对不通过的回执不能进入快照。
    let count = request
        .carried
        .values()
        .map(|paths| paths.len())
        .sum::<usize>();
    if count == 0 || request.carried.len() != 1 {
        return Err(Denied);
    }
    let confirmed = env
        .d1("DB")?
        .prepare(concat!(
            include_str!("registered.sql"),
            " SELECT count(*) AS confirmed FROM registered"
        ))
        .bind(&[
            id.run_id.into(),
            id.run_attempt.into(),
            paths.into(),
            JsValue::NULL,
        ])?
        .first::<usize>(Some("confirmed"))
        .await?
        .ok_or(Service)?;
    Ok(Response::from_json(&(confirmed == count))?)
}

/// 关闭与续期解耦。先撤销全部待发布授权，再以同一事务为整轮刷新保留期限。
pub(super) async fn renew(env: &Env, request: RenewRequest) -> Result<Response, Failure> {
    let db = env.d1("DB")?;
    let paths = carried_paths(&request)?;
    let id = request.identity;
    let fingerprint = BuildIdentity::input_hash(paths.as_bytes());
    let args: [JsValue; 4] = [
        id.run_id.as_str().into(),
        id.run_attempt.as_str().into(),
        paths.into(),
        fingerprint.as_str().into(),
    ];
    let fixed = [
        id.run_id.into(),
        id.run_attempt.into(),
        fingerprint.into(),
        ((Date::now().as_millis() / 1000) as f64).into(),
    ];
    let begin = db
        .prepare(
            "UPDATE ci_rounds SET renewed_at = ?4, renewal_hash = ?3
         WHERE run_id = ?1 AND run_attempt = ?2 AND closed_at IS NOT NULL AND renewed_at IS NULL
              AND operations_since IS NOT NULL AND cancelled = 0",
        )
        .bind(&fixed)?;
    let renew = db
        .prepare(concat!(
            include_str!("registered.sql"),
            include_str!("renew.sql")
        ))
        .bind(&args)?;
    let confirm = db.prepare(
        "SELECT renewed_at FROM ci_rounds WHERE run_id = ?1 AND run_attempt = ?2 AND renewal_hash = ?3"
    ).bind(&fixed[..3])?;
    let results = db.batch(vec![begin, renew, confirm]).await?;
    if results.iter().any(|result| !result.success()) {
        return Err(Service);
    }
    #[derive(Deserialize)]
    struct Renewed {
        renewed_at: i64,
    }
    let value = results
        .last()
        .ok_or(Service)?
        .results::<Renewed>()?
        .pop()
        .ok_or(Failure::Conflict)?;
    Ok(Response::from_json(&value.renewed_at)?)
}
