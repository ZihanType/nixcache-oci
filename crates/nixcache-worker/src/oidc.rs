//! 只接受 GitHub Actions 的 RS256 身份。公钥地址固定，不跟随令牌提供的地址。
use std::cell::RefCell;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use nixcache_core::metadata::{BuildIdentity, MaintenanceIdentity, RepairRequest};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256 as RS256, RsaPublicKeyComponents as RsaKey};
use serde::Deserialize;
use serde_json::{from_slice, from_str};
use worker::{Date, Fetch, Request, Url};

use super::{
    Failure::{self, Denied, Service},
    meter::RequestEnv as Env,
};

const ISSUER: &str = "https://token.actions.githubusercontent.com";
const JWKS: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";
// 每个实例最多缓存五分钟，避免一个作业重复查索引时每次都要访问 GitHub。
const KEY_TTL: u64 = 300;

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: String,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: String,
    iat: u64,
    nbf: u64,
    exp: u64,
    repository: String,
    workflow_ref: String,
    event_name: String,
    run_id: String,
    run_attempt: String,
}

impl Claims {
    fn matches_run(
        &self,
        run_id: &str,
        attempt: &str,
        requested: &str,
        trusted: &str,
        audience: &str,
    ) -> bool {
        self.run_id == run_id
            && self.run_attempt == attempt
            && !trusted.is_empty()
            && requested == trusted
            && self.aud == audience
    }
}

#[derive(Clone, Deserialize)]
struct Key {
    kty: String,
    kid: String,
    alg: String,
    r#use: String,
    n: String,
    e: String,
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Key>,
}

thread_local! {
    static KEYS: RefCell<Option<(u64, Jwks)>> = const { RefCell::new(None) };
}

async fn signing_key(kid: &str, now: u64) -> Result<Key, Failure> {
    if !KEYS.with_borrow(|value| value.as_ref().is_some_and(|(until, _)| now < *until)) {
        let mut response = Fetch::Url(Url::parse(JWKS).map_err(|_| Service)?)
            .send()
            .await
            .map_err(|_| Service)?;
        if response.status_code() != 200 {
            return Err(Service);
        }
        let keys = response.json::<Jwks>().await.map_err(|_| Service)?;
        if keys.keys.is_empty() {
            return Err(Service);
        }
        KEYS.set(Some((now + KEY_TTL, keys)));
    }
    KEYS.with_borrow(|cache| {
        let (_, keys) = cache.as_ref().ok_or(Service)?;
        keys.keys
            .iter()
            .find(|key| {
                key.kid == kid && key.kty == "RSA" && key.alg == "RS256" && key.r#use == "sig"
            })
            .cloned()
            .ok_or(Denied)
    })
}

fn decode(part: &str) -> Result<Vec<u8>, Failure> {
    URL_SAFE_NO_PAD.decode(part).map_err(|_| Denied)
}

async fn verified(token: &str, now: u64) -> Result<Claims, Failure> {
    let (signed, signature) = token.rsplit_once('.').ok_or(Denied)?;
    let (header, payload) = signed.split_once('.').ok_or(Denied)?;
    let header: Header = from_slice(&decode(header)?).map_err(|_| Denied)?;
    if header.alg != "RS256" || header.kid.is_empty() {
        return Err(Denied);
    }
    let key = signing_key(&header.kid, now).await?;
    let key = RsaKey {
        n: decode(&key.n)?,
        e: decode(&key.e)?,
    };
    key.verify(&RS256, signed.as_bytes(), &decode(signature)?)
        .map_err(|_| Denied)?;
    let claims: Claims = from_slice(&decode(payload)?).map_err(|_| Denied)?;
    if claims.iss != ISSUER || now < claims.nbf || now < claims.iat || now >= claims.exp {
        return Err(Denied);
    }
    Ok(claims)
}

async fn signed_claims(req: &Request) -> Result<Claims, Failure> {
    let auth = req.headers().get("Authorization")?.ok_or(Denied)?;
    let token = auth.strip_prefix("Bearer ").ok_or(Denied)?;
    verified(token, Date::now().as_millis() / 1000).await
}

async fn credentials(req: &Request, env: &Env) -> Result<Claims, Failure> {
    let claims = signed_claims(req).await?;
    // 回退后的旧轮次即使 OIDC 尚未过期，也不能重新创建授权或直接提交删除结果。
    let opened = env
        .d1("DB")?
        .prepare("SELECT opened_at FROM recovery WHERE singleton = 1 AND session IS NULL")
        .first::<u64>(Some("opened_at"))
        .await?
        .ok_or(Service)?;
    if claims.iat <= opened {
        return Err(Denied);
    }
    Ok(claims)
}

pub(super) async fn authorize_repair(
    req: &Request,
    env: &Env,
    identity: &MaintenanceIdentity,
    bytes: &[u8],
    event: &str,
) -> Result<(), Failure> {
    let claims = credentials(req, env).await?;
    let repair = env.var("NIXCACHE_REPAIR_WORKFLOW_REF")?.to_string();
    let backups: Vec<String> =
        from_str(&env.var("NIXCACHE_BACKUP_WORKFLOW_REFS")?.to_string()).map_err(|_| Service)?;
    let origin = req.url()?.origin().ascii_serialization();
    if claims.event_name != event
        || claims.workflow_ref != repair
        || !repair.starts_with(&format!("{}/.github/workflows/", claims.repository))
        || repair == env.var("NIXCACHE_WORKFLOW_REF")?.to_string()
        || repair == env.var("NIXCACHE_GC_WORKFLOW_REF")?.to_string()
        || repair == env.var("NIXCACHE_REPORT_WORKFLOW_REF")?.to_string()
        || backups.contains(&repair)
        || !claims.matches_run(
            &identity.run_id,
            &identity.run_attempt,
            &identity.repo,
            &env.var("NIXCACHE_REPO")?.to_string(),
            &RepairRequest::audience(&origin, bytes),
        )
    {
        return Err(Denied);
    }
    Ok(())
}

pub(super) async fn authorize_maintenance(
    req: &Request,
    env: &Env,
    identity: &MaintenanceIdentity,
    purpose: &str,
) -> Result<(), Failure> {
    let claims = credentials(req, env).await?;
    let gc = env.var("NIXCACHE_GC_WORKFLOW_REF")?.to_string();
    let report = env.var("NIXCACHE_REPORT_WORKFLOW_REF")?.to_string();
    let workflows: Vec<String> = match purpose {
        "inventory" if report != gc => vec![report],
        "gc" if report != gc => vec![gc],
        "backup" if claims.workflow_ref != report => {
            from_str(&env.var("NIXCACHE_BACKUP_WORKFLOW_REFS")?.to_string()).map_err(|_| Service)?
        }
        _ => return Err(Denied),
    };
    let workflow = &claims.workflow_ref;
    let repo = env.var("NIXCACHE_REPO")?.to_string();
    let origin = req.url()?.origin().ascii_serialization();
    if !workflows.contains(workflow)
        || *workflow == env.var("NIXCACHE_WORKFLOW_REF")?.to_string()
        || !workflow.starts_with(&format!("{}/.github/workflows/", claims.repository))
        || !matches!(claims.event_name.as_str(), "workflow_dispatch" | "schedule")
        || !claims.matches_run(
            &identity.run_id,
            &identity.run_attempt,
            &identity.repo,
            &repo,
            &identity.audience(&origin, purpose),
        )
    {
        return Err(Denied);
    }
    Ok(())
}

pub(super) async fn authorize(
    req: &Request,
    env: &Env,
    identity: &BuildIdentity,
    purpose: &str,
) -> Result<(), Failure> {
    let claims = signed_claims(req).await?;
    check_build(req, env, identity, purpose, &claims)?;
    bind_round(env, identity, claims.iat).await
}

/// 验收时只认证当前作业。不得为仅重试验收的尝试创建新的发布授权。
pub(super) async fn authenticate(
    req: &Request,
    env: &Env,
    identity: &BuildIdentity,
    purpose: &str,
) -> Result<(), Failure> {
    let claims = credentials(req, env).await?;
    check_build(req, env, identity, purpose, &claims)
}

fn check_build(
    req: &Request,
    env: &Env,
    identity: &BuildIdentity,
    purpose: &str,
    claims: &Claims,
) -> Result<(), Failure> {
    let workflow = env.var("NIXCACHE_WORKFLOW_REF")?.to_string();
    let repo = env.var("NIXCACHE_REPO")?.to_string();
    let origin = req.url()?.origin().ascii_serialization();
    if claims.workflow_ref != workflow
        || !workflow.starts_with(&format!("{}/.github/workflows/", claims.repository))
        || !matches!(
            claims.event_name.as_str(),
            "repository_dispatch" | "workflow_dispatch" | "schedule" | "push"
        )
        || !claims.matches_run(
            &identity.run_id,
            &identity.run_attempt,
            &identity.repo,
            &repo,
            &identity.audience(&origin, purpose),
        )
    {
        return Err(Denied);
    }
    // 来源白名单只限制发布及其收尾，读取仍校验轮次绑定，验收另核对冻结快照。
    if matches!(purpose, "read" | "verify") {
        return Ok(());
    }
    // GitHub 的 ref 描述公共工作流。私有配置分支来自受信作业核实的输入，
    // 由同一个签名受众约束，不能用公共工作流的默认分支代替。
    check_source(env, identity)
}

pub(super) fn check_source(env: &Env, identity: &BuildIdentity) -> Result<(), Failure> {
    let sources: Vec<String> =
        from_str(&env.var("NIXCACHE_SOURCE_REFS")?.to_string()).map_err(|_| Service)?;
    if !sources.is_empty()
        && !identity
            .source_ref
            .as_ref()
            .is_some_and(|source| source.starts_with("refs/heads/") && sources.contains(source))
    {
        return Err(Denied);
    }
    Ok(())
}

/// 每次都核对 D1 恢复屏障和本轮绑定。同轮的后续分页和复用无需再次尝试写入。
async fn bind_round(env: &Env, identity: &BuildIdentity, issued_at: u64) -> Result<(), Failure> {
    #[derive(Deserialize)]
    struct Binding {
        opened_at: u64,
        matches_input: Option<u8>,
    }
    let db = env.d1("DB")?;
    let source = identity.source_ref.as_deref().unwrap_or_default();
    let values = [
        identity.run_id.as_str().into(),
        identity.run_attempt.as_str().into(),
        identity.input_hash.as_str().into(),
        source.into(),
        issued_at.to_string().into(),
    ];
    // 两个绑定字段均非空，只有轮次缺失时比较结果才为 NULL。
    let lookup = db
        .prepare(
            "SELECT opened_at, (input_hash = ?3 AND source_ref = ?4) AS matches_input
             FROM recovery LEFT JOIN ci_rounds ON run_id = ?1 AND run_attempt = ?2
             WHERE singleton = 1 AND session IS NULL",
        )
        .bind(&values[..4])?;
    let binding = lookup.first::<Binding>(None).await?.ok_or(Service)?;
    if issued_at <= binding.opened_at {
        return Err(Denied);
    }
    if let Some(matched) = binding.matches_input {
        return (matched == 1).then_some(()).ok_or(Denied);
    }
    // 多平台可能同时首次登记，事务内复核实际胜出的输入。恢复期间禁止登记。
    let register = db
        .prepare(
            "INSERT INTO ci_rounds (run_id, run_attempt, input_hash, source_ref)
             SELECT ?1, ?2, ?3, ?4 FROM recovery
             WHERE singleton = 1 AND session IS NULL AND opened_at < ?5
             ON CONFLICT(run_id, run_attempt) DO NOTHING",
        )
        .bind(&values)?;
    let results = db.batch(vec![register, lookup]).await?;
    if results.iter().any(|result| !result.success()) {
        return Err(Service);
    }
    let round = results
        .last()
        .ok_or(Service)?
        .results::<Binding>()?
        .pop()
        .ok_or(Service)?;
    if issued_at <= round.opened_at || round.matches_input != Some(1) {
        return Err(Denied);
    }
    Ok(())
}
