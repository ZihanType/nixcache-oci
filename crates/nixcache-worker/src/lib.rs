//! 只处理经认证的元数据请求，归档始终由客户端直接访问 GHCR。
mod backup;
mod gc;
mod meter;
mod oidc;
mod publication;
mod recovery;
mod repair;
mod reuse;
mod verification;

use std::{collections::BTreeSet, pin::Pin};

use nixcache_core::{
    StoreHash,
    gc::{InventoryRequest, VERSION_BATCH, Version},
    metadata::{
        BuildIdentity, Change, ChangesPage, ChangesRequest, IndexPage, IndexRequest, LookupRequest,
        OfficialRequest, PROOF_LIMIT, PrepareRequest, ProofRequest, PublicationBatch,
        PublishRequest, Reader, RenewRequest, ReuseBatch, Route, device_verifier,
    },
};
use serde::Deserialize;
use serde_json::{from_slice, from_str, to_string};
use worker::{Context, Env, Error, Method, Request, Response, Result, event};

use self::{
    Failure::{Denied, Service},
    meter::RequestEnv,
    publication::{Closure, OfficialEntry},
};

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

async fn index(env: &RequestEnv, query: IndexRequest) -> Result<Response> {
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
        .prepare("SELECT entry FROM visible_index WHERE store_hash > ? ORDER BY store_hash LIMIT ?")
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

async fn proofs(env: &RequestEnv, hashes: &[StoreHash]) -> Result<Response, Failure> {
    // 只读已发布且未被隔离的官方记录。构建端取得签名后仍须与本地内容逐项核对。
    let result = env
        .d1("DB")?
        .prepare(
            "SELECT entry FROM visible_official WHERE store_hash IN (SELECT value FROM json_each(?))",
        )
        .bind(&[to_string(hashes).map_err(|_| Service)?.into()])?
        .all()
        .await?;
    if !result.success() {
        return Err(Service);
    }
    let mut evidence = Vec::new();
    for row in result.results::<Row>()? {
        evidence.push(
            from_str::<OfficialEntry>(&row.entry)
                .map_err(|_| Service)?
                .narinfo_meta,
        );
    }
    Ok(Response::from_json(&evidence)?)
}

async fn changes(env: &RequestEnv, query: ChangesRequest) -> Result<Response, Failure> {
    #[derive(Deserialize)]
    struct Updated {
        version: u64,
        store_hash: String,
        entry: Option<String>,
    }
    let result = env.d1("DB")?
        .prepare("SELECT version, store_hash, entry FROM index_changes LEFT JOIN visible_index USING(store_hash) WHERE version > ? ORDER BY version LIMIT ?")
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

async fn authorize_read(req: &Request, env: &RequestEnv, reader: &Reader) -> Result<(), Failure> {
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

async fn dispatch(mut req: Request, env: RequestEnv) -> Result<Response, Failure> {
    if req.method() != Method::Post {
        return Ok(Response::error("Not found", 404)?);
    }
    let Ok(route) = req.path().parse::<Route>() else {
        return Ok(Response::error("Not found", 404)?);
    };
    if route != Route::Recover && recovery::marker(&env).is_some() {
        return Err(Service);
    }
    let limit = route.body_limit();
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
    // 每个端点的异步状态机独立编译，避免首次访问时连带编译其他端点。
    let task: Pin<Box<dyn Future<Output = Result<Response, Failure>> + '_>> = match route {
        Route::Repair => Box::pin(repair::handle(&req, &env, &bytes)),
        Route::RepairRecovered => Box::pin(repair::recovered(&req, &env, &bytes)),
        Route::Retries => Box::pin(repair::retries(&req, &env, &bytes)),
        Route::Recover => Box::pin(recovery::handle(&req, &env, &bytes)),
        Route::Freeze | Route::Verify => Box::pin(verification::handle(
            &req,
            &env,
            &bytes,
            route == Route::Freeze,
        )),
        Route::Reuse => Box::pin(async {
            let body: ReuseBatch = from_slice(&bytes).map_err(|_| Denied)?;
            oidc::authorize(&req, &env, &body.identity, route.purpose().ok_or(Denied)?).await?;
            reuse::register(&env, body).await
        }),
        Route::Batch => Box::pin(async {
            let body: PublicationBatch = from_slice(&bytes).map_err(|_| Denied)?;
            oidc::authorize(&req, &env, &body.identity, route.purpose().ok_or(Denied)?).await?;
            publication::batch(&env, body).await
        }),
        Route::Backup => Box::pin(backup::handle(&req, &env, &bytes)),
        Route::Inventory => Box::pin(async {
            let body: InventoryRequest = from_slice(&bytes).map_err(|_| Denied)?;
            oidc::authorize_maintenance(&req, &env, &body.identity, route.purpose().ok_or(Denied)?)
                .await?;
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
            Ok(Response::from_json(&rows.results::<Version>()?)?)
        }),
        Route::Gc => Box::pin(gc::handle(&req, &env, &bytes)),
        Route::Prepare => Box::pin(async {
            let body: PrepareRequest = from_slice(&bytes).map_err(|_| Denied)?;
            oidc::authorize(&req, &env, &body.identity, route.purpose().ok_or(Denied)?).await?;
            publication::response(publication::prepare(&env, body).await?)
        }),
        Route::Registered | Route::Renew => Box::pin(async {
            let request: RenewRequest = from_slice(&bytes).map_err(|_| Denied)?;
            oidc::authorize(
                &req,
                &env,
                &request.identity,
                route.purpose().ok_or(Denied)?,
            )
            .await?;
            if route == Route::Registered {
                publication::registered(&env, request).await
            } else {
                publication::renew(&env, request).await
            }
        }),
        Route::Close | Route::Cancel => Box::pin(async {
            let identity: BuildIdentity = from_slice(&bytes).map_err(|_| Denied)?;
            oidc::authorize(&req, &env, &identity, route.purpose().ok_or(Denied)?).await?;
            let operation = if route == Route::Cancel {
                Closure::Cancel
            } else {
                Closure::Finish
            };
            publication::close(&env, identity, operation).await
        }),
        Route::Status => Box::pin(async {
            let identity: BuildIdentity = from_slice(&bytes).map_err(|_| Denied)?;
            oidc::authorize(&req, &env, &identity, route.purpose().ok_or(Denied)?).await?;
            publication::status(&env, identity).await
        }),
        Route::Official => Box::pin(async {
            let body: OfficialRequest = from_slice(&bytes).map_err(|_| Denied)?;
            oidc::authorize(&req, &env, &body.identity, route.purpose().ok_or(Denied)?).await?;
            publication::response(publication::official(&env, body).await?)
        }),
        Route::Publish => Box::pin(async {
            let body: PublishRequest = from_slice(&bytes).map_err(|_| Denied)?;
            oidc::authorize(&req, &env, &body.identity, route.purpose().ok_or(Denied)?).await?;
            publication::response(publication::publish(&env, body).await?)
        }),
        Route::Changes => Box::pin(async {
            let body: ChangesRequest = from_slice(&bytes).map_err(|_| Denied)?;
            authorize_read(&req, &env, &body.identity).await?;
            changes(&env, body).await
        }),
        Route::Lookup => Box::pin(async {
            let body: LookupRequest = from_slice(&bytes).map_err(|_| Denied)?;
            authorize_read(&req, &env, &body.identity).await?;
            publication::lookup_one(&env, body).await
        }),
        Route::Proofs => Box::pin(async {
            let ProofRequest { identity, hashes } = from_slice(&bytes).map_err(|_| Denied)?;
            if !(1..=PROOF_LIMIT).contains(&hashes.len())
                || hashes.iter().collect::<BTreeSet<_>>().len() != hashes.len()
            {
                return Err(Denied);
            }
            oidc::authorize(&req, &env, &identity, route.purpose().ok_or(Denied)?).await?;
            proofs(&env, &hashes).await
        }),
        Route::Index => Box::pin(async {
            let query: IndexRequest = from_slice(&bytes).map_err(|_| Denied)?;
            authorize_read(&req, &env, &query.identity).await?;
            Ok(index(&env, query).await?)
        }),
    };
    task.await
}

#[event(fetch)]
async fn main(req: Request, env: Env, _: Context) -> Result<Response> {
    let env = RequestEnv::new(env);
    let response = match dispatch(req, env.clone()).await {
        Ok(response) => response,
        Err(Denied) => Response::error("Unauthorized", 401)?,
        Err(Service) => Response::error("Unavailable", 503)?,
        Err(Failure::Conflict) => Response::error("Conflict", 409)?,
    };
    response
        .headers()
        .set("Cache-Control", "private, no-store")?;
    env.report(&response);
    Ok(response)
}
