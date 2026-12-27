//! 维护能力独立于 D1。恢复会话只能由同时持有 Worker 配置与 D1 管理权限的本机发起。
use nixcache_core::{
    backup::{Recovery, Saved},
    metadata::{BATCH_LIMIT, BuildIdentity},
};
use serde_json::{from_slice, json, to_string};
use worker::{Date, Request, Response};

use super::{
    Failure::{self, Denied, Service},
    backup,
    meter::RequestEnv as Env,
};

pub(super) fn marker(env: &Env) -> Option<String> {
    env.secret("NIXCACHE_MAINTENANCE")
        .ok()
        .map(|secret| secret.to_string())
}

pub(super) async fn handle(req: &Request, env: &Env, bytes: &[u8]) -> Result<Response, Failure> {
    let auth = req.headers().get("Authorization")?.ok_or(Denied)?;
    let proof = auth.strip_prefix("Bearer ").ok_or(Denied)?;
    let session = BuildIdentity::input_hash(proof.as_bytes());
    if marker(env).as_ref() != Some(&session) {
        return Err(Denied);
    }
    let db = env.d1("DB")?;
    if db
        .prepare("SELECT 1 AS n FROM recovery WHERE singleton = 1 AND session = ?")
        .bind(&[session.as_str().into()])?
        .first::<u32>(Some("n"))
        .await?
        != Some(1)
    {
        return Err(Denied);
    }
    let mut writes = Vec::new();
    match from_slice(bytes).map_err(|_| Denied)? {
        Recovery::Read { after } => return backup::page(env, after).await,
        Recovery::Reset => {
            // 清空生产索引会触发待回收登记，所以最后才清理删除任务和归档。
            // 保留轮次身份以拒绝迟到操作。作废续期凭据，防止原收尾材料重新冻结并授权旧修复。
            for sql in [
                "UPDATE ci_rounds SET closed_at = coalesce(closed_at, unixepoch()), cancelled = 1,
                     renewed_at = NULL, renewal_hash = NULL WHERE cancelled = 0",
                "DELETE FROM verification_snapshots",
                "DELETE FROM pending_publications",
                "DELETE FROM waiting_references",
                "DELETE FROM publication_operations",
                "DELETE FROM reuse_batches",
                "DELETE FROM reuse_redirects",
                "DELETE FROM production_index",
                "DELETE FROM official_substitutes",
                "DELETE FROM pending_reclaims",
                "DELETE FROM archives",
                "DELETE FROM index_changes",
            ] {
                writes.push(db.prepare(sql));
            }
        }
        Recovery::Insert(items) => {
            if items.is_empty() || items.len() > BATCH_LIMIT {
                return Err(Denied);
            }
            let key = env.var("NIXCACHE_PUBLIC_KEY")?.to_string();
            for (hash, item) in items {
                let fingerprint = item.fingerprint(&hash, &key).ok_or(Denied)?;
                match item {
                    Saved::Private {
                        published,
                        run_id,
                        run_attempt,
                    } => {
                        let entry = to_string(&published.entry).map_err(|_| Service)?;
                        let insert = db.prepare(
                            "INSERT INTO production_index
                             (store_hash, entry, fingerprint, run_id, run_attempt, manifest_digest)
                             VALUES (?, ?, ?, ?, ?, ?)",
                        );
                        writes.push(insert.bind(&[
                            hash.as_str().into(),
                            entry.into(),
                            fingerprint.into(),
                            run_id.into(),
                            run_attempt.into(),
                            published.manifest_digest.as_str().into(),
                        ])?);
                        // publish_entry 触发器会重建归档和引用。在同一个事务还原原始保留时间。
                        writes.push(
                            db.prepare(
                                "UPDATE upload_ledger SET retained_at = ? WHERE store_hash = ?",
                            )
                            .bind(&[(published.retained_at as f64).into(), hash.as_str().into()])?,
                        );
                    }
                    Saved::Official { narinfo_meta } => {
                        let entry = json!({"narinfo_meta": narinfo_meta}).to_string();
                        let insert = db.prepare(
                            "INSERT INTO official_substitutes (store_hash, entry, fingerprint)
                             VALUES (?, ?, ?)",
                        );
                        writes.push(insert.bind(&[
                            hash.as_str().into(),
                            entry.into(),
                            fingerprint.into(),
                        ])?);
                    }
                }
            }
        }
        Recovery::Isolate(faults) => {
            if faults.is_empty() || faults.len() > BATCH_LIMIT {
                return Err(Denied);
            }
            // 旧表要求快照各列非空。恢复时新发现的缺失使用非数字来源和空字段，
            // 不伪造运行或冻结记录，也不会匹配任何真实修复作业的运行号。
            let input = to_string(&faults).map_err(|_| Service)?;
            writes.push(db.prepare(
                "INSERT INTO archive_faults
                 (digest, manifest_digest, compressed_size, blob_missing, manifest_missing,
                  source_run, source_attempt, snapshot_round, snapshot_digest, frozen_at, confirmed_at, recovered)
                 SELECT a.digest, a.manifest_digest, a.compressed_size,
                    f.value ->> '$.blob_missing', f.value ->> '$.manifest_missing',
                    coalesce(f.value ->> '$.snapshot.run', 'recovery'),
                    coalesce(f.value ->> '$.snapshot.attempt', ''),
                    coalesce(f.value ->> '$.snapshot.round', ''),
                    coalesce(f.value ->> '$.snapshot.digest', ''),
                    coalesce(f.value ->> '$.snapshot.frozen_at', 0),
                    f.value ->> '$.confirmed_at', 1
                 FROM json_each(?) f JOIN archives a ON a.digest = f.key"
            ).bind(&[input.into()])?);
        }
        Recovery::Probe { repo, public_key } => {
            if repo != env.var("NIXCACHE_REPO")?.to_string()
                || public_key != env.var("NIXCACHE_PUBLIC_KEY")?.to_string()
            {
                return Err(Denied);
            }
            // 与 GC 使用相同的 Worker UTC 秒和含截止秒的判断，恢复方不得自行指定时间。
            let at = Date::now().as_millis() / 1000;
            return Ok(Response::from_json(&at)?);
        }
    }
    if db
        .batch(writes)
        .await?
        .iter()
        .any(|result| !result.success())
    {
        return Err(Service);
    }
    Ok(Response::from_json(&())?)
}
