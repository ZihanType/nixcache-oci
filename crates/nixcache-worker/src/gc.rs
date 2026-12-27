//! D1 只提供保留证据并管理逻辑回收，包权限始终由原生客户端持有。
use nixcache_core::{
    NarDigest,
    gc::{
        Archive, CleanupCost, ExpiredPage, ExpiredPath, GcCommit, GcOperation, GcRequest,
        VERSION_BATCH,
    },
};
use serde::Deserialize;
use serde_json::{from_slice, to_string};
use worker::{Date, Request, Response};

use super::{
    Failure::{self, Denied, Service},
    meter::RequestEnv as Env,
    oidc,
};

#[derive(Deserialize)]
struct DigestRow {
    digest: NarDigest,
}

pub(super) async fn handle(req: &Request, env: &Env, bytes: &[u8]) -> Result<Response, Failure> {
    let body: GcRequest = from_slice(bytes).map_err(|_| Denied)?;
    oidc::authorize_maintenance(req, env, &body.identity, "gc").await?;
    let db = env.d1("DB")?;
    let now = (Date::now().as_millis() / 1000) as i64;
    match body.operation {
        GcOperation::QueueOrphans(versions) => {
            if versions.is_empty() || versions.len() > VERSION_BATCH {
                return Err(Denied);
            }
            // 原生工具已核实孤立清单和 Packages 创建时间。禁止覆盖已有或待发布的归档。
            let input = to_string(&versions).map_err(|_| Service)?;
            let results = db.batch(vec![
                db.prepare("INSERT INTO archives(digest, compressed_size, manifest_digest)
                    SELECT value ->> '$.digest', value ->> '$.compressed_size', value ->> '$.manifest_digest'
                    FROM json_each(?1) v WHERE NOT EXISTS (
                        SELECT 1 FROM pending_publications p WHERE p.manifest_digest IS NOT NULL
                          AND p.entry ->> '$.nar_digest' = v.value ->> '$.digest' AND p.expires_at > ?2
                    ) ON CONFLICT(digest) DO NOTHING")
                    .bind(&[input.as_str().into(), (now as f64).into()])?,
                db.prepare("INSERT INTO pending_reclaims(digest)
                    SELECT a.digest FROM json_each(?1) v CROSS JOIN archives a
                    WHERE a.digest = v.value ->> '$.digest'
                      AND a.manifest_digest = v.value ->> '$.manifest_digest'
                      AND a.compressed_size = v.value ->> '$.compressed_size'
                      AND NOT EXISTS (SELECT 1 FROM upload_ledger l WHERE l.digest = a.digest)
                    ON CONFLICT(digest) DO NOTHING").bind(&[input.into()])?,
            ]).await?;
            if results.iter().any(|result| !result.success()) {
                return Err(Service);
            }
            Ok(Response::from_json(&())?)
        }
        GcOperation::Confirm(ref versions) | GcOperation::Record(ref versions) => {
            if versions.is_empty() || versions.len() > VERSION_BATCH {
                return Err(Denied);
            }
            let statement = if matches!(body.operation, GcOperation::Record(_)) {
                concat!(
                    include_str!("reclaimable.sql"),
                    "DELETE FROM archives WHERE digest IN (SELECT digest FROM eligible) RETURNING digest"
                )
            } else {
                concat!(
                    include_str!("reclaimable.sql"),
                    "SELECT digest FROM eligible"
                )
            };
            let input = to_string(&versions).map_err(|_| Service)?;
            let result = db
                .prepare(statement)
                .bind(&[input.into(), (now as f64).into()])?
                .all()
                .await?;
            if !result.success() {
                return Err(Service);
            }
            let digests = result
                .results::<DigestRow>()?
                .into_iter()
                .map(|row| row.digest)
                .collect::<Vec<_>>();
            Ok(Response::from_json(&digests)?)
        }
        GcOperation::Inventory { at, after } => {
            if at > now {
                return Err(Denied);
            }
            let result = db
                .prepare(include_str!("gc_inventory.sql"))
                .bind(&[
                    (at as f64).into(),
                    after.as_deref().unwrap_or_default().into(),
                ])?
                .all()
                .await?;
            if !result.success() {
                return Err(Service);
            }
            Ok(Response::from_json(&result.results::<Archive>()?)?)
        }
        GcOperation::Commit { at } => {
            #[derive(Deserialize)]
            struct Count {
                removed: usize,
            }
            if at > now {
                return Err(Denied);
            }
            let mut results = db.batch(vec![
                // 先撤下依赖过期私有归档的官方证明，防止再次发布时误判为就绪。
                // 这些证明均不可从保留根到达，因此同一事务内第二次计算的过期集合不变。
                db.prepare(concat!(include_str!("expired.sql"),
                    ", broken(store_hash) AS (
                        SELECT store_hash FROM expired
                        UNION
                        SELECT r.store_hash FROM broken b CROSS JOIN official_references r
                        WHERE r.reference = b.store_hash
                    )
                    DELETE FROM official_substitutes WHERE store_hash IN (SELECT store_hash FROM broken)"))
                    .bind(&[(at as f64).into()])?,
                db.prepare(concat!(include_str!("expired.sql"),
                    "DELETE FROM production_index WHERE store_hash IN (SELECT store_hash FROM expired)"))
                    .bind(&[(at as f64).into()])?,
                db.prepare("SELECT changes() AS removed"),
                db.prepare("DELETE FROM pending_reclaims WHERE EXISTS (
                    SELECT 1 FROM upload_ledger WHERE digest = pending_reclaims.digest
                )"),
                // 两天独立回执再留一天重试余量。每四小时一轮，每日六轮，单批可清理四天积压。
                // 强制取消也必须先封存，保留轮次主键，防止清理操作明细后重放。
                db.prepare("UPDATE ci_rounds SET closed_at = coalesce(closed_at, ?1), operations_since = NULL
                    WHERE (run_id, run_attempt) IN (
                        SELECT run_id, run_attempt FROM ci_rounds
                        WHERE operations_since IS NOT NULL
                          AND max(operations_since, coalesce(closed_at, 0)) < ?1 - 3 * 86400
                        ORDER BY max(operations_since, coalesce(closed_at, 0)) LIMIT 24
                    )").bind(&[(at as f64).into()])?,
            ]).await?;
            if results.len() != 5 || results.iter().any(|result| !result.success()) {
                return Err(Service);
            }
            let count = results.remove(2).results::<Count>()?.pop().ok_or(Service)?;
            // 单独报告封存过期轮次、删除发布和批次明细的成本，仍计入请求总数。缺计量不阻塞回收。
            let cleanup = results.last().and_then(|result| {
                let meta = result.meta().ok()??;
                Some(CleanupCost {
                    read: meta.rows_read? as u64,
                    written: meta.rows_written? as u64,
                })
            });
            Ok(Response::from_json(&GcCommit {
                removed: count.removed,
                cleanup,
            })?)
        }
        GcOperation::Expired { at, after } => {
            let at = at.unwrap_or(now);
            if at > now {
                return Err(Denied);
            }
            // 仅传路径和摘要，每页至多 512 行，不取整份签名元数据。
            let result = db
                .prepare(concat!(
                    include_str!("expired.sql"),
                    "
                SELECT store_hash, entry ->> '$.narinfo_meta.store_path' AS path, digest
                FROM expired JOIN production_index USING(store_hash)
                WHERE store_hash > ?2 ORDER BY store_hash LIMIT 512"
                ))
                .bind(&[
                    (at as f64).into(),
                    after.as_deref().unwrap_or_default().into(),
                ])?
                .all()
                .await?;
            if !result.success() {
                return Err(Service);
            }
            Ok(Response::from_json(&ExpiredPage {
                at,
                paths: result.results::<ExpiredPath>()?,
            })?)
        }
    }
}
