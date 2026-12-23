pub mod error;
mod state;
mod store;
mod transport;

pub use error::WorkerStoreError;
mod nar;
use std::cell::RefCell;

use http::HeaderMap;
use nar::download;
use nixcache_core::{CACHE_INDEX_VERSION, StoreHash};
use nixcache_ghcr::{GHCR_HOST, OciReadLimits, RegistryCredentials, canonical_repository};
use worker::{Env, Headers, Method, Request, Response, Result, Router, event};

use crate::{
    store::{CacheStore, DEFAULT_INDEX_TTL_SECS, WorkerOciClient, WorkerProxyConfig},
    transport::{WorkerFetchTransport, cancel_body, fetch_with_retry},
};

pub fn parse_upstream_list(upstream_str: &str) -> Vec<String> {
    upstream_str
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn get_worker_config(env: &Env) -> Result<WorkerProxyConfig> {
    for key in ["NIXCACHE_REGISTRY", "NIXCACHE_REGISTRY_KIND"] {
        if env.var(key).is_ok() || env.secret(key).is_ok() {
            return Err(worker::Error::from(format!(
                "{key} has been removed, unset it"
            )));
        }
    }
    let repo = env
        .var("NIXCACHE_REPO")
        .map(|v| v.to_string())
        .map_err(|_| worker::Error::from("NIXCACHE_REPO environment variable must be set"))?;
    if repo.is_empty() || repo == "YOUR_GITHUB_USERNAME_OR_ORG/YOUR_REPO_NAME" {
        return Err(worker::Error::from(
            "NIXCACHE_REPO must be configured with your actual GitHub repository (currently using default placeholder)",
        ));
    }

    let repo = canonical_repository(&repo).map_err(WorkerStoreError::from)?;
    let baseline_tag = env
        .var("NIXCACHE_BASELINE_TAG")
        .map(|v| v.to_string())
        .unwrap_or_else(|_| "cache-index".to_string());

    let upstream_str = env
        .var("NIXCACHE_UPSTREAM_CACHES")
        .map(|v| v.to_string())
        .unwrap_or_else(|_| "https://cache.nixos.org".to_string());
    let upstream_caches = parse_upstream_list(&upstream_str);
    if upstream_caches
        .iter()
        .any(|url| url != "https://cache.nixos.org")
        || upstream_caches.len() > 1
    {
        return Err(worker::Error::from("only cache.nixos.org is supported"));
    }

    let baseline_ttl_secs = env
        .var("NIXCACHE_INDEX_TTL")
        .ok()
        .and_then(|v| v.to_string().parse().ok())
        .unwrap_or(DEFAULT_INDEX_TTL_SECS);

    Ok(WorkerProxyConfig {
        repo,
        baseline_tag,
        upstream_caches,
        baseline_ttl_secs,
    })
}

// 每个 Worker 实例只保留最近使用的一组只读客户端和元数据。凭据变化时一并替换。
thread_local! {
    static READ_CLIENT: RefCell<Option<(RegistryCredentials, CacheStore)>> = const { RefCell::new(None) };
}

fn get_store(env: &Env) -> Result<CacheStore> {
    let config = get_worker_config(env)?;
    let github_token = env
        .secret("GITHUB_TOKEN")
        .or_else(|_| env.var("GITHUB_TOKEN"))
        .map(|v| v.to_string())
        .unwrap_or_default();
    let registry_username = env.var("REGISTRY_USERNAME").ok().map(|v| v.to_string());
    let credentials = match registry_username {
        Some(username) => RegistryCredentials::with_username(username, github_token),
        None => RegistryCredentials::new(github_token),
    };

    READ_CLIENT.with(|slot| {
        if let Some((previous, store)) = slot.borrow().as_ref()
            && previous == &credentials
            && store.config() == &config
        {
            return Ok(store.clone());
        }
        let oci_client = WorkerOciClient::with_transport(
            GHCR_HOST,
            &config.repo,
            credentials.clone(),
            false,
            WorkerFetchTransport,
            OciReadLimits::default(),
        )
        .map_err(WorkerStoreError::from)?;
        let store = CacheStore::new(oci_client, config);
        slot.replace(Some((credentials, store.clone())));
        Ok(store)
    })
}

// 认证入口读取后移除内部来源头。归档正文始终保持流式传输。
fn sourced(mut response: Response, source: &str) -> Result<Response> {
    response.headers_mut().set("X-NixCache-Source", source)?;
    Ok(response)
}

#[event(fetch)]
pub async fn main(req: Request, env: Env, _ctx: worker::Context) -> Result<Response> {
    // 所有路由（包括健康检查）必须先拒绝旧配置，避免返回看似正常的状态。
    let store = match get_store(&env) {
        Ok(store) => store,
        Err(error) => return Response::error(error.to_string(), 500),
    };
    let router = Router::with_data(store);

    router
        .get("/nix-cache-info", |_req, _ctx| {
            let body = "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n";
            let headers = Headers::new();
            headers.set("Content-Type", "text/x-nix-cache-info")?;
            Ok(Response::ok(body)?.with_headers(headers))
        })
        .get_async("/public-key", |_req, ctx| async move {
            let store = &ctx.data;
            match store.get_public_key().await {
                Ok(Some(public_key)) => {
                    let headers = Headers::new();
                    headers.set("Content-Type", "text/x-nix-public-key")?;
                    Ok(Response::ok(format!("{}\n", public_key))?.with_headers(headers))
                }
                Ok(None) => Response::error("No public key configured", 404),
                Err(e) => Response::error(format!("Failed to load public key: {}", e), 500),
            }
        })
        .get_async("/_status", |_req, ctx| async move {
            let store = &ctx.data;
            let status_data = store.get_status().await;
            Response::from_json(&status_data)
        })
        .post_async("/_refresh", |_req, ctx| async move {
            let store = &ctx.data;
            match store.force_refresh().await {
                Ok(refresh_res) => {
                    let status = store.get_status().await;
                    let res = serde_json::json!({
                        "refreshed": true,
                        "entries": refresh_res.total_entries,
                        "warmed_shards": refresh_res.warmed_shards,
                        "manifest_digest": status.manifest_digest,
                    });
                    Response::from_json(&res)
                }
                Err(e) => {
                    let res = serde_json::json!({
                        "refreshed": false,
                        "error": e.to_string(),
                    });
                    Response::from_json(&res)
                }
            }
        })
        .get_async("/nar/:nar_name", |req, ctx| async move {
            let nar_name = match ctx.param("nar_name") {
                Some(name) => name,
                None => return Response::error("Missing NAR name", 400),
            };

            let content_type_str = if nar_name.ends_with(".xz") {
                "application/x-xz"
            } else {
                "application/x-nix-nar"
            };

            let store = &ctx.data;

            if !nar_name.contains(".nar")
                || !nar_name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
            {
                return Response::error("NAR not found", 404);
            }
            let client = store.oci_client();
            let mode = ctx
                .env
                .var("NIXCACHE_NAR_DELIVERY")
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "proxy".to_owned());
            let redirect = match mode.as_str() {
                "proxy" => false,
                "redirect" => true,
                _ => return Response::error("Invalid delivery mode", 500),
            };
            match store.lookup_nar_digest(nar_name).await {
                Ok(Some(digest)) => {
                    let url = client
                        .blobs()
                        .url(digest.as_str())
                        .map_err(WorkerStoreError::from)?;
                    let result =
                        download(&req, Some(client), &url, redirect, content_type_str).await;
                    store.set_remote_status(
                        result.is_ok(),
                        result.is_err().then(|| "NAR unavailable".to_owned()),
                    );
                    return sourced(
                        result.or_else(|_| Response::error("NAR unavailable", 502))?,
                        "private",
                    );
                }
                Err(_) => return Response::error("Index unavailable", 502),
                Ok(None) => {}
            }
            for cache_url in &store.config().upstream_caches {
                let url = format!("{cache_url}/nar/{nar_name}");
                match download(&req, None, &url, false, content_type_str).await {
                    Ok(response) if response.status_code() == 404 => continue,
                    Ok(response) => return sourced(response, "official"),
                    Err(_) => return Response::error("Upstream unavailable", 502),
                }
            }
            Response::error("NAR not found", 404)
        })
        .get_async("/:hash_ext", |_req, ctx| async move {
            let hash_ext = match ctx.param("hash_ext") {
                Some(h) => h,
                None => return Response::error("Missing parameter", 400),
            };

            let Some(store_hash) = hash_ext
                .strip_suffix(".narinfo")
                .and_then(|s| StoreHash::parse(s).ok())
            else {
                return Response::error("Not found", 404);
            };

            let store = &ctx.data;

            match store.lookup_narinfo(&store_hash).await {
                Ok(Some(res)) => {
                    let headers = Headers::new();
                    headers.set("Content-Type", "text/x-nix-narinfo")?;
                    headers.set("X-NixCache-Version", &CACHE_INDEX_VERSION.to_string())?;
                    if res.self_healed {
                        headers.set("X-NixCache-Self-Healed", "1")?;
                    } else {
                        headers.set("X-NixCache-Self-Healed", "0")?;
                    }
                    if let Some(shard_id) = res.shard_id {
                        headers.set("X-NixCache-Shard", &shard_id.to_string())?;
                    }
                    if let Some(ref digest) = res.manifest_digest {
                        headers.set("X-NixCache-Digest", digest)?;
                    }
                    return sourced(
                        Response::ok(&res.narinfo_content)?.with_headers(headers),
                        "private",
                    );
                }
                Ok(None) => {}
                Err(_) => return Response::error("Index unavailable", 502),
            }

            // 只有上游明确返回 404 才能继续，网络及权限故障不可伪装成缓存缺失。
            for cache_url in &store.config().upstream_caches {
                let url = format!("{cache_url}/{store_hash}.narinfo");
                let Ok(resp) = fetch_with_retry(&url, Method::Get, &HeaderMap::new()).await else {
                    return Response::error("Upstream unavailable", 502);
                };
                if resp.status_code() == 200 {
                    let headers = Headers::new();
                    headers.set("Content-Type", "text/x-nix-narinfo")?;
                    headers.set("X-NixCache-Version", &CACHE_INDEX_VERSION.to_string())?;
                    headers.set("X-NixCache-Self-Healed", "0")?;
                    return sourced(resp.with_headers(headers), "official");
                }
                cancel_body(&resp).await;
                if resp.status_code() != 404 {
                    return Response::error("Upstream unavailable", 502);
                }
            }

            let headers = Headers::new();
            headers.set("X-NixCache-Version", &CACHE_INDEX_VERSION.to_string())?;
            headers.set("X-NixCache-Self-Healed", "0")?;
            Ok(Response::error("narinfo not found", 404)?.with_headers(headers))
        })
        .run(req, env)
        .await
}

#[cfg(test)]
mod tests {
    use super::parse_upstream_list;

    #[test]
    fn test_worker_upstream_parsing() {
        let single = "https://cache.nixos.org";
        assert_eq!(
            parse_upstream_list(single),
            vec!["https://cache.nixos.org".to_string()]
        );

        let comma_separated = "https://cache.nixos.org, https://nix-community.cachix.org";
        assert_eq!(
            parse_upstream_list(comma_separated),
            vec![
                "https://cache.nixos.org".to_string(),
                "https://nix-community.cachix.org".to_string()
            ]
        );

        let mixed_whitespace = "  https://cache.nixos.org \n  https://nix-community.cachix.org ,  ";
        assert_eq!(
            parse_upstream_list(mixed_whitespace),
            vec![
                "https://cache.nixos.org".to_string(),
                "https://nix-community.cachix.org".to_string()
            ]
        );

        let empty = "   \n\t  ";
        assert!(parse_upstream_list(empty).is_empty());
    }
}
