//! 使用 Worker 的时钟和 D1 首次冻结记录裁定窗口。读请求永不登记新轮次或触发续期。
use nixcache_core::metadata::SnapshotRequest;
use serde_json::from_slice;
use worker::{Date, Request, Response};

use super::{
    Failure::{self, Conflict, Denied},
    meter::RequestEnv as Env,
    oidc,
};

/// ADR-0030 从首次冻结起算，单位为秒。
pub(super) const RETRY_WINDOW: i64 = 24 * 60 * 60;

pub(super) async fn handle(
    req: &Request,
    env: &Env,
    bytes: &[u8],
    freeze: bool,
) -> Result<Response, Failure> {
    let body: SnapshotRequest = from_slice(bytes).map_err(|_| Denied)?;
    let id = &body.identity;
    let purpose = if freeze { "freeze" } else { "verify" };
    oidc::authenticate(req, env, id, purpose).await?;
    let frozen_at = check(env, &body, freeze).await?;
    Ok(Response::from_json(&frozen_at)?)
}

pub(super) async fn check(env: &Env, body: &SnapshotRequest, freeze: bool) -> Result<i64, Failure> {
    let id = &body.identity;
    let attempt = id.run_attempt.parse::<u64>().map_err(|_| Denied)?;
    if body.round == 0
        || body.round > attempt
        || (freeze && body.round != attempt)
        || body.digest.len() != 64
        || !body.digest.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err(Denied);
    }
    let db = env.d1("DB")?;
    let now = (Date::now().as_millis() / 1000) as i64;
    let args = [
        id.run_id.as_str().into(),
        body.round.to_string().into(),
        id.input_hash.as_str().into(),
        id.source_ref.as_deref().unwrap_or_default().into(),
        body.renewed_at.to_string().into(),
        body.digest.as_str().into(),
        (now as f64).into(),
    ];
    if freeze {
        // 同一轮重交时保留首份摘要和时间，由下方同一查询拒绝任何不同的材料。
        db.prepare(
            "INSERT INTO verification_snapshots(run_id, run_attempt, digest, frozen_at)
             SELECT run_id, run_attempt, ?6, ?7 FROM ci_rounds
             WHERE run_id = ?1 AND run_attempt = ?2 AND input_hash = ?3 AND source_ref = ?4
               AND closed_at IS NOT NULL AND renewed_at = ?5
             ON CONFLICT(run_id, run_attempt) DO NOTHING",
        )
        .bind(&args)?
        .run()
        .await?;
    }
    // 24 小时从首次冻结起计算，满 24 小时即失效，不能重置。
    let frozen_at = db.prepare(
        "SELECT frozen_at FROM verification_snapshots JOIN ci_rounds USING (run_id, run_attempt)
         WHERE run_id = ?1 AND run_attempt = ?2 AND input_hash = ?3 AND source_ref = ?4
           AND renewed_at = ?5 AND digest = ?6 AND status = 'frozen'
           AND frozen_at >= renewed_at",
    ).bind(&args[..6])?.first::<i64>(Some("frozen_at")).await?.ok_or(Conflict)?;
    if now < frozen_at || now - frozen_at >= RETRY_WINDOW {
        return Err(Conflict);
    }
    Ok(frozen_at)
}
