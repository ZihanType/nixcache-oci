//! 一次取齐本批生产依据。验签后只登记成功项，丢失响应时按相同内容重放。
use std::collections::BTreeMap;

use nixcache_core::{
    NarDigest, StoreHash,
    metadata::{
        BatchError, BatchResult, BuildIdentity, Prepare, PublicationState, Published, REUSE_LIMIT,
        ReuseBatch, verified_content,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{from_str, to_string, to_vec};
use worker::{Response, wasm_bindgen::JsValue};

use super::{
    Failure::{self, Denied, Service},
    meter::{Database, RequestEnv as Env},
    publication::{OfficialEntry, isolation, operation},
};

#[derive(Deserialize)]
struct Candidate {
    position: usize,
    entry: Option<String>,
    manifest_digest: Option<NarDigest>,
    version: Option<u64>,
    retained_at: Option<i64>,
    retain_until: Option<i64>,
    official: Option<String>,
    pending: Option<String>,
    pending_official: Option<String>,
    isolation: Option<String>,
}

// 私有版本由索引变更游标唯一标识，官方证明只在验签通过后采用其签名。
#[derive(Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
enum Revision {
    Private(u64),
    Official(String),
}

impl Candidate {
    fn decide(
        self,
        item: &Prepare,
        key: &str,
        accepted: &mut BTreeMap<StoreHash, Revision>,
    ) -> BatchResult {
        use BatchError::{Conflict, Denied, Unavailable};

        if key != item.public_key {
            return Err(Denied);
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|old| *old != item.fingerprint)
        {
            return Err(Conflict);
        }
        let mut state = PublicationState {
            published: None,
            official: None,
            pending: self.pending.is_some(),
            isolation: isolation(self.isolation, &item.fingerprint, key).map_err(|e| match e {
                Failure::Conflict => Conflict,
                _ => Unavailable,
            })?,
        };
        if let Some(entry) = self.entry {
            let entry = from_str(&entry).map_err(|_| Unavailable)?;
            let (hash, proof) = verified_content(&entry, key).ok_or(Unavailable)?;
            if hash != item.store_hash || proof != item.fingerprint {
                return Err(Conflict);
            }
            state.published = Some(Published {
                entry,
                manifest_digest: self.manifest_digest.ok_or(Unavailable)?,
                retained_at: self.retained_at.ok_or(Unavailable)?,
                retain_until: self.retain_until.ok_or(Unavailable)?,
            });
            state.pending = false;
            accepted.insert(hash, Revision::Private(self.version.ok_or(Unavailable)?));
        } else if let Some(proof) = self.official.as_ref().or(self.pending_official.as_ref()) {
            let evidence = from_str::<OfficialEntry>(proof)
                .map_err(|_| Unavailable)?
                .narinfo_meta;
            let (hash, proof) = evidence.verify().ok_or(Unavailable)?;
            if hash != item.store_hash || proof != item.fingerprint {
                return Err(Conflict);
            }
            state.pending = self.official.is_none();
            if !state.pending {
                accepted.insert(hash, Revision::Official(evidence.signature.clone()));
            }
            state.official = Some(evidence);
        }
        Ok(state)
    }
}

// 只有首次分流需要保留请求摘要。原批次仍按已提交的身份复核，原逐项请求仍由逐项入口去重。
async fn redirected(db: &Database, args: &[JsValue]) -> Result<bool, Failure> {
    let mark = db
        .prepare(
            "INSERT INTO reuse_redirects (run_id, run_attempt, batch_id)
         SELECT ?1, ?2, ?3 FROM reuse_policy CROSS JOIN ci_rounds
         WHERE singleton = 1 AND mode = 'single'
           AND run_id = ?1 AND run_attempt = ?2 AND closed_at IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM reuse_batches WHERE run_id = ?1 AND run_attempt = ?2 AND batch_id = ?3
           )
         ON CONFLICT DO NOTHING",
        )
        .bind(args)?;
    let lookup = db
        .prepare(
            "SELECT closed_at, EXISTS (
             SELECT 1 FROM reuse_redirects WHERE run_id = ?1 AND run_attempt = ?2 AND batch_id = ?3
         ) AS redirected
         FROM reuse_policy CROSS JOIN ci_rounds
         WHERE singleton = 1 AND run_id = ?1 AND run_attempt = ?2",
        )
        .bind(args)?;
    #[derive(Deserialize)]
    struct Dispatch {
        closed_at: Option<i64>,
        redirected: u8,
    }
    let mut results = db.batch(vec![mark, lookup]).await?;
    if results.iter().any(|result| !result.success()) {
        return Err(Service);
    }
    let decision = results
        .pop()
        .ok_or(Service)?
        .results::<Dispatch>()?
        .pop()
        .ok_or(Service)?;
    if decision.closed_at.is_some() {
        return Err(Denied);
    }
    Ok(decision.redirected != 0)
}

pub(super) async fn register(env: &Env, batch: ReuseBatch) -> Result<Response, Failure> {
    let ReuseBatch {
        identity,
        batch_id,
        items,
    } = batch;
    if !(1..=REUSE_LIMIT).contains(&items.len())
        || batch_id != BuildIdentity::input_hash(&to_vec(&items).map_err(|_| Service)?)
    {
        return Err(Denied);
    }
    let key = env.var("NIXCACHE_PUBLIC_KEY")?.to_string();
    if key.is_empty() {
        return Err(Denied);
    }
    let db = env.d1("DB")?;
    // 以本次登记在 D1 读到的模式为准。客户端沿用逐项复核协议，每个请求独立验权。
    let mut args: Vec<JsValue> = vec![
        identity.run_id.as_str().into(),
        identity.run_attempt.as_str().into(),
        batch_id.as_str().into(),
    ];
    if redirected(&db, &args).await? {
        let results: Vec<BatchResult> = items.iter().map(|_| Err(BatchError::Recheck)).collect();
        return Ok(Response::from_json(&results)?);
    }
    let hashes = items
        .iter()
        .map(|item| &item.store_hash)
        .collect::<Vec<_>>();
    args[2] = to_string(&hashes).map_err(|_| Service)?.into();
    let result = db
        .prepare(include_str!("reuse.sql"))
        .bind(&args)?
        .all()
        .await?;
    if !result.success() {
        return Err(Service);
    }
    let mut rows = result.results::<Candidate>()?;
    rows.sort_unstable_by_key(|row| row.position);
    if rows.len() != items.len() {
        return Err(Denied);
    }
    let mut writes = Vec::new();
    let mut accepted = BTreeMap::new();
    let mut results = Vec::with_capacity(items.len());
    for (item, row) in items.iter().zip(rows) {
        let decision = row.decide(item, &key, &mut accepted);
        if matches!(decision, Err(BatchError::Conflict)) {
            writes.push(operation(
                &db,
                &identity,
                &item.store_hash,
                &item.fingerprint,
                true,
            )?);
        }
        results.push(decision);
    }

    // 判定与写入之间可能已关轮，或已有其他作业改动索引。在写事务中复核各自版本，
    // 无需拷贝大型引用集合。重复登记只读原结果，不能把失效的旧依据写回。
    let entries = to_string(&accepted).map_err(|_| Service)?;
    args[2] = batch_id.into();
    args.push(entries.as_str().into());
    if !accepted.is_empty() {
        writes.push(db.prepare(
            "INSERT INTO reuse_batches (run_id, run_attempt, batch_id, entries)
             SELECT ?1, ?2, ?3, ?4 FROM ci_rounds
             WHERE run_id = ?1 AND run_attempt = ?2 AND closed_at IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM reuse_redirects WHERE run_id = ?1 AND run_attempt = ?2 AND batch_id = ?3
               )
               AND NOT EXISTS (
                   SELECT 1 FROM json_each(?4) path
                   WHERE CASE path.type
                      WHEN 'integer' THEN (SELECT version FROM index_changes WHERE store_hash = path.key)
                      ELSE (SELECT entry ->> '$.narinfo_meta.signature' FROM visible_official
                            WHERE store_hash = path.key)
                   END IS NOT path.value
               )
             ON CONFLICT DO NOTHING",
        ).bind(&args)?);
    }
    if !writes.is_empty() {
        #[derive(Deserialize)]
        struct Registered {
            entries: Option<String>,
        }
        writes.push(
            db.prepare(
                "SELECT b.entries FROM ci_rounds r LEFT JOIN reuse_batches b
             ON b.run_id = r.run_id AND b.run_attempt = r.run_attempt AND b.batch_id = ?3
             WHERE r.run_id = ?1 AND r.run_attempt = ?2 AND r.closed_at IS NULL",
            )
            .bind(&args[..3])?,
        );
        let committed = db.batch(writes).await?;
        if committed.iter().any(|r| !r.success()) {
            return Err(Service);
        }
        let saved = committed
            .last()
            .ok_or(Service)?
            .results::<Registered>()?
            .pop()
            .ok_or(Denied)?;
        if !accepted.is_empty() {
            let saved = saved.entries.ok_or(Service)?;
            if saved != entries {
                // 另一台机器可能已发布原批次未命中的项。保留不可变的原登记，
                // 只有新生效或版本变化的项需要单独复核，不能让原命中一起失败。
                let old: BTreeMap<StoreHash, Revision> = from_str(&saved).map_err(|_| Service)?;
                for (item, result) in items.iter().zip(&mut results) {
                    if matches!(result, Ok(state) if !state.pending && (state.published.is_some() || state.official.is_some()))
                        && old.get(&item.store_hash) != accepted.get(&item.store_hash)
                    {
                        *result = Err(BatchError::Recheck);
                    }
                }
            }
        }
    }
    Ok(Response::from_json(&results)?)
}
