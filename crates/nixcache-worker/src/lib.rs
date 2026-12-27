//! 只处理经认证的元数据请求，归档始终由客户端直接访问 GHCR。
mod backup;
mod gc;
mod oidc;
mod publication;
mod recovery;
mod verification;

use nixcache_core::{
    StoreHash,
    gc::{InventoryRequest, VERSION_BATCH, Version},
    metadata::{
        BATCH_LIMIT, BuildIdentity, Change, ChangesPage, ChangesRequest, IndexPage, IndexRequest,
        LookupRequest, OfficialRequest, PrepareRequest, PublicationBatch, PublishRequest, Reader,
        RenewRequest, device_verifier,
    },
};
use serde::Deserialize;
use serde_json::{from_slice, from_str};
use worker::{Context, Env, Error, Method, Request, Response, Result, event};

use self::Failure::{Denied, Service};

enum Failure {
    Denied,
    Service,
    Conflict,
}

impl From<Error> for Failure {
    fn from(_: Error) -> Self {
        Service
    }
}

#[derive(Deserialize)]
struct Row {
    entry: String,
}

// 游标由主键索引定位。每页最多 64 项，即使单项达到请求上限也至多读取 16 MiB 正文。
const MAX_ENTRIES: u16 = 64;

async fn index(env: &Env, query: IndexRequest) -> Result<Response> {
    // 在第一页之前记下起点，读取完所有页后补齐期间的变更。
    let cursor = if query.after.is_none() {
        Some(
            env.d1("DB")?
                .prepare("SELECT COALESCE(MAX(version),0) AS v FROM index_changes")
                .first::<u64>(Some("v"))
                .await?
                .ok_or_else(|| Error::RustError("cursor".into()))?,
        )
    } else {
        None
    };
    let limit = query.limit.unwrap_or(MAX_ENTRIES).clamp(1, MAX_ENTRIES);
    let after = query.after.as_deref().unwrap_or_default();
    let result = env
        .d1("DB")?
        .prepare(
            "SELECT entry FROM production_index WHERE store_hash > ? ORDER BY store_hash LIMIT ?",
        )
        .bind(&[after.into(), u32::from(limit).into()])?
        .all()
        .await?;
    if !result.success() {
        return Response::error("Unavailable", 503);
    }
    let mut page = IndexPage {
        cursor,
        public_key: Some(env.var("NIXCACHE_PUBLIC_KEY")?.to_string()),
        entries: Vec::new(),
        next: None,
    };
    for row in result.results::<Row>()? {
        page.entries.push(from_str(&row.entry)?);
    }
    if page.entries.len() == usize::from(limit) {
        page.next = page.entries.last().and_then(|entry| entry.store_hash());
    }
    Response::from_json(&page)
}

async fn changes(env: &Env, query: ChangesRequest) -> Result<Response, Failure> {
    #[derive(Deserialize)]
    struct Updated {
        version: u64,
        store_hash: String,
        entry: Option<String>,
    }
    let result = env.d1("DB")?
        .prepare("SELECT version, store_hash, entry FROM index_changes LEFT JOIN production_index USING(store_hash) WHERE version > ? ORDER BY version LIMIT ?")
        .bind(&[query.after.to_string().into(), u32::from(MAX_ENTRIES).into()])?
        .all().await?;
    if !result.success() {
        return Err(Service);
    }
    let mut changes = Vec::new();
    for row in result.results::<Updated>()? {
        changes.push(Change {
            version: row.version,
            store_hash: StoreHash::parse(&row.store_hash).map_err(|_| Service)?,
            entry: row
                .entry
                .map(|value| from_str(&value))
                .transpose()
                .map_err(|_| Service)?,
        });
    }
    Ok(Response::from_json(&ChangesPage {
        public_key: env.var("NIXCACHE_PUBLIC_KEY")?.to_string(),
        more: changes.len() == usize::from(MAX_ENTRIES),
        changes,
    })?)
}

async fn authorize_read(req: &Request, env: &Env, reader: &Reader) -> Result<(), Failure> {
    match reader {
        Reader::Actions(identity) => oidc::authorize(req, env, identity, "read").await,
        Reader::Device { repo } => {
            if repo.is_empty() || *repo != env.var("NIXCACHE_REPO")?.to_string() {
                return Err(Denied);
            }
            let auth = req.headers().get("Authorization")?.ok_or(Denied)?;
            let verifier = auth
                .strip_prefix("Bearer ")
                .and_then(device_verifier)
                .ok_or(Denied)?;
            let device = env
                .d1("DB")?
                .prepare("SELECT name FROM read_devices JOIN recovery ON singleton = 1 AND session IS NULL WHERE verifier = ?")
                .bind(&[verifier.into()])?
                .first::<String>(Some("name"))
                .await?;
            device.map(|_| ()).ok_or(Denied)
        }
    }
}

async fn dispatch(mut req: Request, env: Env) -> Result<Response, Failure> {
    if req.method() != Method::Post {
        return Ok(Response::error("Not found", 404)?);
    }
    // 身份仅含仓库名、轮次、分支与输入摘要。发布和回收为引用集合与受控归档批次留出 256 KiB。
    let route = req.path();
    if route != "/v1/recover" && recovery::marker(&env).is_some() {
        return Err(Service);
    }
    let limit = match route.as_str() {
        "/v1/recover" => BATCH_LIMIT * 256 * 1024,
        "/v1/backup" | "/v1/inventory" | "/v1/freeze" | "/v1/verify" | "/v1/index"
        | "/v1/changes" | "/v1/lookup" | "/v1/publish-status" | "/v1/publish-close" => 4096,
        "/v1/gc" | "/v1/publish" | "/v1/prepare" | "/v1/official" => 256 * 1024,
        "/v1/batch" => BATCH_LIMIT * 256 * 1024,
        // D1 绑定单个值最大 2 MiB。只传上轮复用路径的去重哈希，不传回执。
        "/v1/renew" => 2 * 1024 * 1024,
        _ => return Ok(Response::error("Not found", 404)?),
    };
    let length = req
        .headers()
        .get("Content-Length")?
        .and_then(|v| v.parse::<usize>().ok());
    if !matches!(length, Some(n) if (1..=limit).contains(&n))
        || req.headers().get("Content-Type")?.as_deref() != Some("application/json")
    {
        return Err(Denied);
    }
    let bytes = req.bytes().await.map_err(|_| Denied)?;
    if Some(bytes.len()) != length {
        return Err(Denied);
    }
    if route == "/v1/recover" {
        return recovery::handle(&req, &env, &bytes).await;
    }
    if matches!(route.as_str(), "/v1/freeze" | "/v1/verify") {
        return verification::handle(&req, &env, &bytes, route == "/v1/freeze").await;
    }
    if route == "/v1/batch" {
        let body: PublicationBatch = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &body.identity, "publish").await?;
        return publication::batch(&env, body).await;
    }
    if route == "/v1/backup" {
        return backup::handle(&req, &env, &bytes).await;
    }
    if route == "/v1/inventory" {
        let body: InventoryRequest = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize_maintenance(&req, &env, &body.identity, "inventory").await?;
        let after = body.after.as_ref().map_or("", |digest| digest.as_str());
        // 仅返回生产路径还在引用的去重归档，不暴露路径或待回收操作。
        let rows = env
            .d1("DB")?
            .prepare(
                "SELECT digest, manifest_digest, compressed_size FROM archives a
             WHERE digest > ?1 AND EXISTS (SELECT 1 FROM upload_ledger l WHERE l.digest = a.digest)
             ORDER BY digest LIMIT ?2",
            )
            .bind(&[after.into(), (VERSION_BATCH as u32).into()])?
            .all()
            .await?;
        if !rows.success() {
            return Err(Service);
        }
        return Ok(Response::from_json(&rows.results::<Version>()?)?);
    }
    if route == "/v1/gc" {
        return gc::handle(&req, &env, &bytes).await;
    }
    if route == "/v1/prepare" {
        let body: PrepareRequest = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &body.identity, "publish").await?;
        return publication::response(publication::prepare(&env, body).await?);
    }
    if route == "/v1/renew" {
        let request: RenewRequest = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &request.identity, "renew").await?;
        return publication::renew(&env, request).await;
    }
    if route == "/v1/publish-close" {
        let identity: BuildIdentity = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &identity, "close").await?;
        return publication::close(&env, identity).await;
    }
    if route == "/v1/publish-status" {
        let identity: BuildIdentity = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &identity, "publish").await?;
        return publication::status(&env, identity).await;
    }
    if route == "/v1/official" {
        let body: OfficialRequest = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &body.identity, "publish").await?;
        return publication::response(publication::official(&env, body).await?);
    }
    if route == "/v1/publish" {
        let body: PublishRequest = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &body.identity, "publish").await?;
        return publication::response(publication::publish(&env, body).await?);
    }
    if route == "/v1/changes" {
        let body: ChangesRequest = from_slice(&bytes).map_err(|_| Denied)?;
        authorize_read(&req, &env, &body.identity).await?;
        return changes(&env, body).await;
    }
    if route == "/v1/lookup" {
        let body: LookupRequest = from_slice(&bytes).map_err(|_| Denied)?;
        authorize_read(&req, &env, &body.identity).await?;
        return publication::lookup_one(&env, body).await;
    }
    let query: IndexRequest = from_slice(&bytes).map_err(|_| Denied)?;
    authorize_read(&req, &env, &query.identity).await?;
    Ok(index(&env, query).await?)
}

#[event(fetch)]
async fn main(req: Request, env: Env, _: Context) -> Result<Response> {
    let response = match dispatch(req, env).await {
        Ok(response) => response,
        Err(Denied) => Response::error("Unauthorized", 401)?,
        Err(Service) => Response::error("Unavailable", 503)?,
        Err(Failure::Conflict) => Response::error("Conflict", 409)?,
    };
    response
        .headers()
        .set("Cache-Control", "private, no-store")?;
    Ok(response)
}
