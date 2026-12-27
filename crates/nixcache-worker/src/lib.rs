//! 只处理经认证的元数据查询，归档始终由客户端直接访问 GHCR。
mod oidc;

use nixcache_core::metadata::{BuildIdentity, ProductionIndex};
use serde::Deserialize;
use serde_json::from_str;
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

async fn index(env: &Env) -> Result<Response> {
    let result = env
        .d1("DB")?
        .prepare("SELECT entry FROM production_index")
        .all()
        .await?;
    if !result.success() {
        return Response::error("Unavailable", 503);
    }
    let mut entries = Vec::new();
    for row in result.results::<Row>()? {
        entries.push(from_str(&row.entry)?);
    }
    Response::from_json(&ProductionIndex { entries })
}

async fn dispatch(mut req: Request, env: Env) -> Result<Response, Failure> {
    if req.path() != "/v1/index" || req.method() != Method::Post {
        return Ok(Response::error("Not found", 404)?);
    }
    // 仅允许小型 JSON 身份请求，4 KiB 足以容纳仓库名、轮次、分支与输入摘要。
    let length = req
        .headers()
        .get("Content-Length")?
        .and_then(|v| v.parse::<usize>().ok());
    if !matches!(length, Some(1..=4096))
        || req.headers().get("Content-Type")?.as_deref() != Some("application/json")
    {
        return Err(Denied);
    }
    let identity: BuildIdentity = req.json().await.map_err(|_| Denied)?;
    oidc::authorize(&req, &env, &identity, "read").await?;
    Ok(index(&env).await?)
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
