//! 只处理经认证的元数据请求，归档始终由客户端直接访问 GHCR。
mod oidc;
mod publication;

use nixcache_core::metadata::{
    BuildIdentity, IndexPage, IndexRequest, LookupRequest, OfficialRequest, PrepareRequest,
    PublishRequest,
};
use serde::Deserialize;
use serde_json::{from_slice, from_str};
use worker::{Context, Env, Error, Method, Request, Response, Result, event};

use self::Failure::{Denied, Service};

enum Failure {
    Denied,
    Service,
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

async fn index(env: &Env, query: IndexRequest) -> Result<Response> {
    // 游标由主键索引定位。每页最多 64 项，即使单项达到请求上限也至多读取 16 MiB 正文。
    const MAX_ENTRIES: u16 = 64;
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

async fn dispatch(mut req: Request, env: Env) -> Result<Response, Failure> {
    if req.method() != Method::Post {
        return Ok(Response::error("Not found", 404)?);
    }
    // 身份仅含仓库名、轮次、分支与输入摘要。发布另为大型引用集合留出 256 KiB。
    let route = req.path();
    let limit = match route.as_str() {
        "/v1/index" | "/v1/lookup" | "/v1/publish-status" | "/v1/publish-close" => 4096,
        "/v1/publish" | "/v1/prepare" | "/v1/official" => 256 * 1024,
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
    if route == "/v1/prepare" {
        let body: PrepareRequest = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &body.identity, "publish").await?;
        return publication::prepare(&env, body).await;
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
        return publication::official(&env, body).await;
    }
    if route == "/v1/publish" {
        let body: PublishRequest = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &body.identity, "publish").await?;
        return publication::publish(&env, body).await;
    }
    if route == "/v1/lookup" {
        let body: LookupRequest = from_slice(&bytes).map_err(|_| Denied)?;
        oidc::authorize(&req, &env, &body.identity, "read").await?;
        return publication::lookup_one(&env, body).await;
    }
    let query: IndexRequest = from_slice(&bytes).map_err(|_| Denied)?;
    oidc::authorize(&req, &env, &query.identity, "read").await?;
    Ok(index(&env, query).await?)
}

#[event(fetch)]
async fn main(req: Request, env: Env, _: Context) -> Result<Response> {
    let response = match dispatch(req, env).await {
        Ok(response) => response,
        Err(Denied) => Response::error("Unauthorized", 401)?,
        Err(Service) => Response::error("Unavailable", 503)?,
    };
    response
        .headers()
        .set("Cache-Control", "private, no-store")?;
    Ok(response)
}
