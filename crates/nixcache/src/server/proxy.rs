use std::{
    io::ErrorKind,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, State},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::TryStreamExt;
use nixcache_core::StoreHash;
use nixcache_ghcr::{
    OciClient, OciError, ReqwestTransport,
    range::{range_headers, validate_partial},
};
use reqwest::{Client, Response as UpstreamResponse};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::sleep;
use tracing::error;

use super::{
    download::{Downloads, Source, THRESHOLD},
    error::ProxyIndexError,
    health::ReadHealth,
};
use crate::{receipt::nix32, server::index::CacheIndex};

#[derive(Clone)]
pub struct AppState {
    pub repo: String,
    pub index: CacheIndex,
    pub oci_client: OciClient<ReqwestTransport>,
    pub http_client: Client,
}

// 只累计本次代理会话实际转发的归档正文，包括范围响应，不计元数据请求。
#[derive(Clone, Default)]
struct NarTraffic(Arc<AtomicU64>);

#[derive(Serialize)]
struct StatusResponse {
    nar_bytes: u64,
    remote_connected: bool,
    integrity_error: bool,
    remote_error: Option<String>,
    registry: String,
    repo: String,
    baseline_entries: usize,
    total_unique_entries: usize,
    index_entries: usize,
    index_ttl: u64,
    baseline_ttl: u64,
    upstream: Vec<String>,
}

// 以不同的缓存 URL 区分查找范围，避免 Nix 在两个模式间复用缓存命中记录。
#[derive(Clone, Copy)]
struct PrivateOnly;

pub fn create_router(state: AppState) -> Router {
    let cache = Router::new()
        .route("/nix-cache-info", get(serve_cache_info))
        .route("/public-key", get(serve_public_key))
        .route("/{hash_ext}", get(serve_narinfo))
        .route("/nar/{nar_name}", get(serve_nar));
    Router::new()
        .nest("/private", cache.clone().layer(Extension(PrivateOnly)))
        .merge(cache)
        .route("/nar/{size}/{digest}/{nar_name}", get(serve_nar))
        .route("/_status", get(serve_status))
        .route("/_refresh", post(handle_refresh))
        .layer(Extension(NarTraffic::default()))
        .with_state(state)
}

async fn serve_cache_info() -> impl IntoResponse {
    let body = "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n";
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/x-nix-cache-info"),
    );
    (StatusCode::OK, headers, body)
}

fn read_failure(health: Option<&Extension<ReadHealth>>, error: &ProxyIndexError) -> Response {
    if let Some(Extension(health)) = health {
        health.failed(error);
    }
    StatusCode::BAD_GATEWAY.into_response()
}

async fn serve_public_key(
    State(state): State<AppState>,
    health: Option<Extension<ReadHealth>>,
) -> impl IntoResponse {
    let result = match state.index.get_public_key().await {
        Ok(result) => result,
        Err(e) => return read_failure(health.as_ref(), &e),
    };
    if let Some(pubkey) = result {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/x-nix-public-key"),
        );
        let body = format!("{}\n", pubkey);
        (StatusCode::OK, headers, body).into_response()
    } else {
        (StatusCode::NOT_FOUND, "No public key configured\n").into_response()
    }
}

async fn serve_status(
    State(state): State<AppState>,
    Extension(traffic): Extension<NarTraffic>,
    health: Option<Extension<ReadHealth>>,
) -> impl IntoResponse {
    let (remote_connected, remote_error) = state.index.remote_status();
    let (remote_connected, integrity_error) = health
        .map_or((remote_connected, false), |Extension(h)| {
            (h.connected(remote_connected), h.status().1)
        });
    let counts = state.index.get_entry_counts().await;
    let config = state.index.config();

    let status = StatusResponse {
        nar_bytes: traffic.0.load(Ordering::Relaxed),
        remote_connected,
        integrity_error,
        remote_error,
        registry: state.index.registry().to_string(),
        repo: state.repo.clone(),
        baseline_entries: counts.baseline_entries,
        total_unique_entries: counts.total_unique_entries,
        index_entries: counts.total_unique_entries,
        index_ttl: config.baseline_ttl.as_secs(),
        baseline_ttl: config.baseline_ttl.as_secs(),
        upstream: state.index.upstream_caches().to_vec(),
    };
    (StatusCode::OK, axum::Json(status))
}

async fn handle_refresh(
    State(state): State<AppState>,
    health: Option<Extension<ReadHealth>>,
) -> impl IntoResponse {
    match state.index.force_refresh().await {
        Ok(count) => {
            if let Some(Extension(health)) = health {
                health.refreshed();
            }
            let res = json!({
                "refreshed": true,
                "entries": count
            });
            (StatusCode::OK, axum::Json(res))
        }
        Err(e) => {
            if let Some(Extension(health)) = health {
                health.failed(&e);
            }
            let res = json!({
                "refreshed": false,
                "integrity_error": matches!(e, ProxyIndexError::Integrity),
                "error": e.to_string()
            });
            (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(res))
        }
    }
}

// 与 GHCR 读取采用同一退避间隔，连接及临时网关错误最多重试两次。正文开始后不重放。
async fn upstream(client: &Client, url: &str, headers: HeaderMap) -> Option<UpstreamResponse> {
    let mut delays = [250, 500].into_iter();
    loop {
        let result = client.get(url).headers(headers.clone()).send().await;
        let retry = match &result {
            Ok(resp) => matches!(resp.status().as_u16(), 502..=504 | 522 | 524),
            Err(error) => error.is_connect() || error.is_timeout() || error.is_request(),
        };
        if retry && let Some(delay) = delays.next() {
            drop(result);
            sleep(Duration::from_millis(delay)).await;
        } else {
            return result.ok();
        }
    }
}

async fn serve_narinfo(
    State(state): State<AppState>,
    Path(hash_ext): Path<String>,
    private: Option<Extension<PrivateOnly>>,
    health: Option<Extension<ReadHealth>>,
) -> Response {
    let Some(store_hash) = hash_ext
        .strip_suffix(".narinfo")
        .filter(|s| StoreHash::parse(s).is_ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    // 全局索引读取失败时不能把私有路径哈希转发给上游。
    let result = match state.index.lookup(store_hash).await {
        Ok(result) => result,
        Err(e) => return read_failure(health.as_ref(), &e),
    };
    let respond = |body: String, is_private| {
        let body = if let Some(Extension(health)) = &health {
            let Some(verified) = health.verify(store_hash, &body, is_private) else {
                error!("缓存元数据或签名校验失败 {store_hash}");
                return StatusCode::BAD_GATEWAY.into_response();
            };
            verified
        } else {
            body
        };
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/x-nix-narinfo"));
        (StatusCode::OK, headers, body).into_response()
    };
    if let Some(entry) = result {
        return respond(entry.to_narinfo_string(), true);
    }

    // 仅在明确缺失时继续尝试后续上游。
    if private.is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    for cache_url in state.index.upstream_caches() {
        let upstream_url = format!("{}/{}.narinfo", cache_url, store_hash);
        match upstream(&state.http_client, &upstream_url, HeaderMap::new()).await {
            Some(resp) if resp.status() == StatusCode::OK => {
                let Ok(body) = resp.text().await else {
                    return StatusCode::BAD_GATEWAY.into_response();
                };
                return respond(body, false);
            }
            Some(resp) if resp.status() == StatusCode::NOT_FOUND => continue,
            _ => return StatusCode::BAD_GATEWAY.into_response(),
        }
    }

    StatusCode::NOT_FOUND.into_response()
}

fn copy_validators(source: &HeaderMap, dest: &mut HeaderMap) {
    for name in ["content-range", "etag", "last-modified"] {
        if let Some(value) = source.get(name) {
            dest.insert(name, value.clone());
        }
    }
}

#[derive(Deserialize)]
struct ArchivePath {
    nar_name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: String,
}

async fn segmented(
    downloads: &Downloads,
    health: Option<&Extension<ReadHealth>>,
    source: Source,
    expected: String,
    total: u64,
    traffic: NarTraffic,
    content_type: &'static str,
) -> Response {
    let result = downloads
        .body(source, expected, total, move |bytes| {
            traffic.0.fetch_add(bytes, Ordering::Relaxed);
        })
        .await;
    let body = match result {
        Ok(body) => body,
        Err(e) if e.kind() == ErrorKind::InvalidData => {
            return read_failure(health, &ProxyIndexError::Integrity);
        }
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CONTENT_LENGTH, HeaderValue::from(total));
    (headers, body).into_response()
}

async fn serve_nar(
    State(state): State<AppState>,
    Path(ArchivePath {
        nar_name,
        size: file_size,
        digest: file_digest,
    }): Path<ArchivePath>,
    Extension(traffic): Extension<NarTraffic>,
    downloads: Option<Extension<Downloads>>,
    health: Option<Extension<ReadHealth>>,
    private: Option<Extension<PrivateOnly>>,
    request: HeaderMap,
) -> Response {
    if !nar_name.contains(".nar")
        || !nar_name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let content_type_str = if nar_name.ends_with(".xz") {
        "application/x-xz"
    } else {
        "application/x-nix-nar"
    };

    // 私有命中直接转发 GHCR 数据流。
    let result = match state.index.find_nar(&nar_name).await {
        Ok(result) => result,
        Err(e) => return read_failure(health.as_ref(), &e),
    };
    if let Some((digest, size)) = result {
        // 私有索引已记录压缩大小，无需为探测大小额外打开整包下载。
        if let Some(Extension(downloads)) = &downloads
            && !request.contains_key("range")
            && let Some(total) = size.filter(|len| *len >= THRESHOLD)
            && let Ok(expected) = nix32(digest.as_str())
        {
            let source = Source::Private(
                Arc::new(state.oci_client.clone()),
                digest.as_str().to_owned(),
            );
            return segmented(
                downloads,
                health.as_ref(),
                source,
                expected,
                total,
                traffic,
                content_type_str,
            )
            .await;
        }
        match state
            .oci_client
            .blobs()
            .stream_range(digest.as_str(), &request)
            .await
        {
            Ok(resp) if resp.status.is_success() => {
                state.index.set_remote_status(true, None);
                let content_len = resp.content_length();
                let mut headers = HeaderMap::new();
                headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                headers.insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                );
                if let Ok(val) = HeaderValue::from_str(content_type_str) {
                    headers.insert(CONTENT_TYPE, val);
                }
                if let Some(len) = content_len {
                    headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
                }

                copy_validators(&resp.headers, &mut headers);
                let body = Body::from_stream(resp.stream.inspect_ok(move |b| {
                    traffic.0.fetch_add(b.len() as u64, Ordering::Relaxed);
                }));
                return (resp.status, headers, body).into_response();
            }
            Err(OciError::BlobDownloadFailed(StatusCode::RANGE_NOT_SATISFIABLE)) => {
                return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            }
            Err(error) => {
                if let Some(Extension(health)) = &health {
                    health.failed(&ProxyIndexError::from_read(&error));
                }
                // 底层错误可能带有临时签名地址，日志和状态只记录归档摘要。
                error!("无法读取 GHCR 归档 {digest}");
                state
                    .index
                    .set_remote_status(false, Some(format!("Failed to stream blob {digest}")));
            }
            Ok(resp) => {
                state.index.set_remote_status(
                    false,
                    Some(format!(
                        "Failed to stream blob {}: HTTP {}",
                        digest, resp.status
                    )),
                );
            }
        }
        return StatusCode::BAD_GATEWAY.into_response();
    }

    // 回退仅传递范围和条件，不携带客户端凭据。
    if private.is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    for cache_url in state.index.upstream_caches() {
        let upstream_url = format!("{}/nar/{}", cache_url, nar_name);
        if let Some(Extension(downloads)) = &downloads
            && !request.contains_key("range")
            && file_size >= THRESHOLD
            && let Ok(expected) = nix32(&format!("sha256:{file_digest}"))
        {
            let source = Source::Official(state.http_client.clone(), upstream_url);
            return segmented(
                downloads,
                health.as_ref(),
                source,
                expected,
                file_size,
                traffic,
                content_type_str,
            )
            .await;
        }
        match upstream(&state.http_client, &upstream_url, range_headers(&request)).await {
            Some(resp) if matches!(resp.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT) => {
                let content_len = resp.content_length();
                let mut headers = HeaderMap::new();
                headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                if let Ok(val) = HeaderValue::from_str(content_type_str) {
                    headers.insert(CONTENT_TYPE, val);
                }
                if let Some(len) = content_len {
                    headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
                }

                let status = resp.status();
                if status == StatusCode::PARTIAL_CONTENT
                    && validate_partial(&request, resp.headers()).is_err()
                {
                    return StatusCode::BAD_GATEWAY.into_response();
                }
                copy_validators(resp.headers(), &mut headers);
                let stream = resp.bytes_stream().inspect_ok(move |b| {
                    traffic.0.fetch_add(b.len() as u64, Ordering::Relaxed);
                });
                let body = Body::from_stream(stream);
                return (status, headers, body).into_response();
            }
            Some(resp) if resp.status() == StatusCode::NOT_FOUND => continue,
            Some(resp) if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE => {
                let mut headers = HeaderMap::new();
                copy_validators(resp.headers(), &mut headers);
                return (resp.status(), headers).into_response();
            }
            _ => return StatusCode::BAD_GATEWAY.into_response(),
        }
    }

    StatusCode::NOT_FOUND.into_response()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::Request;
    use http_body_util::BodyExt;
    use nixcache_core::{
        CacheIndexRoot, IndexEntry, NarDigest, NarInfoMeta, ShardDataPayload, StoreHash,
        SystemArch, calculate_shard_id,
    };
    use nixcache_ghcr::create_tokio_reqwest_client;
    use serde_json::{Value, from_slice};
    use tempfile::tempdir;
    use tower::ServiceExt;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    use super::*;
    use crate::server::index::{CacheIndex, CascadingProxyConfig};

    async fn personal_router(upstream: String) -> Router {
        let index = CacheIndex::with_config(
            CascadingProxyConfig {
                repo: "test/repo".into(),
                upstream_caches: vec![upstream],
                ..Default::default()
            },
            "",
        )
        .unwrap();
        index
            .update_sharded_baseline_in_memory(CacheIndexRoot::new("test/repo", "ghcr.io"), vec![])
            .await;
        let router = create_router(AppState {
            repo: "test/repo".into(),
            index,
            oci_client: create_tokio_reqwest_client(
                "ghcr.io",
                "test/repo",
                "",
                true,
                Default::default(),
            )
            .unwrap(),
            http_client: Client::builder().http1_only().build().unwrap(),
        })
        .layer(Extension(Downloads::new(None)));
        ReadHealth::monitor(router, "test:key".into())
    }

    async fn get_response(router: &Router, path: &str) -> Response {
        router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn bun_url(router: &Router) -> String {
        let response = get_response(router, "/rp0k8bjpf5j3pqq5k0pw5kymqmp4fyql.narinfo").await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.into()).unwrap();
        let path = text
            .lines()
            .find_map(|line| line.strip_prefix("URL: "))
            .unwrap();
        assert!(
            path.starts_with("nar/40938644/19q9ivlwbpdbhbbchmssmqdwaip806p9rhnm68hh0b25hb4jr7mk/")
        );
        format!("/{path}")
    }

    async fn status(router: &Router, path: &str) -> Value {
        let response = get_response(router, path).await;
        assert_eq!(response.status(), StatusCode::OK);
        from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    #[tokio::test]
    async fn malformed_root_and_truncated_upstream_reach_the_guard() {
        let server = MockServer::start().await;
        let dir = tempdir().unwrap();
        let registry = server.address().to_string();
        let index = CacheIndex::with_config(
            CascadingProxyConfig {
                repo: "test/repo".into(),
                registry: registry.clone(),
                index_dir: dir.path().to_owned(),
                ..Default::default()
            },
            "",
        )
        .unwrap();
        let app = ReadHealth::monitor(
            create_router(AppState {
                repo: "test/repo".into(),
                index,
                oci_client: create_tokio_reqwest_client(
                    &registry,
                    "test/repo",
                    "",
                    true,
                    Default::default(),
                )
                .unwrap(),
                http_client: Client::new(),
            }),
            "test:key".into(),
        );
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("invalid manifest"))
            .expect(1)
            .mount(&server)
            .await;
        let refresh = app
            .clone()
            .oneshot(
                Request::post("/_runs/test/_refresh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(refresh.status().is_server_error());
        let state = status(&app, "/_runs/test/_status").await;
        assert_eq!(state["integrity_error"], true);
        assert_eq!(state["remote_connected"], false);

        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes("short"))
            .expect(1)
            .mount(&server)
            .await;
        let router = personal_router(server.uri()).await;
        let data = get_response(
            &router,
            "/nar/40938644/19q9ivlwbpdbhbbchmssmqdwaip806p9rhnm68hh0b25hb4jr7mk/test.nar.xz",
        )
        .await;
        assert!(data.into_body().collect().await.is_err());
        assert_eq!(status(&router, "/_status").await["integrity_error"], true);
    }

    #[tokio::test]
    async fn official_request_uses_file_hash_and_starts_with_a_range_after_restart() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rp0k8bjpf5j3pqq5k0pw5kymqmp4fyql.narinfo"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(include_str!("../nix/bun.narinfo")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let url = bun_url(&personal_router(server.uri()).await).await;
        let name = url.rsplit('/').next().unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/nar/{name}")))
            .and(header("range", "bytes=0-2097151"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-range", "bytes 0-2097151/40938644")
                    .set_body_bytes(vec![0; 2097152]),
            )
            .expect(1)
            .mount(&server)
            .await;
        let response = get_response(&personal_router(server.uri()).await, &url).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_LENGTH], "40938644");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_cache_info_endpoint() {
        let index = CacheIndex::with_config(
            CascadingProxyConfig {
                repo: "test/repo".to_string(),
                upstream_caches: vec!["https://cache.nixos.org".to_string()],
                ..Default::default()
            },
            "",
        )
        .unwrap();
        let mut root = CacheIndexRoot::new("test/repo", "ghcr.io");
        root.public_key = "test-key-1:abcd".to_string();
        index.update_sharded_baseline_in_memory(root, vec![]).await;

        let state = AppState {
            repo: "test/repo".to_string(),
            index,
            oci_client: create_tokio_reqwest_client(
                "ghcr.io",
                "test/repo",
                "",
                true,
                Default::default(),
            )
            .unwrap(),
            http_client: Client::new(),
        };

        let app = create_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/nix-cache-info")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/x-nix-cache-info"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body_str = String::from_utf8_lossy(&body);
        assert!(body_str.contains("StoreDir: /nix/store"));
        assert!(body_str.contains("WantMassQuery: 1"));
        assert!(body_str.contains("Priority: 40"));
    }

    #[tokio::test]
    async fn test_public_key_endpoint_present_and_missing() {
        let index = CacheIndex::with_config(
            CascadingProxyConfig {
                repo: "test/repo".to_string(),
                upstream_caches: vec![],
                ..Default::default()
            },
            "",
        )
        .unwrap();
        let mut root = CacheIndexRoot::new("test/repo", "ghcr.io");
        root.public_key = "test-key-1:abcd".to_string();
        index.update_sharded_baseline_in_memory(root, vec![]).await;

        let state = AppState {
            repo: "test/repo".to_string(),
            index: index.clone(),
            oci_client: create_tokio_reqwest_client(
                "ghcr.io",
                "test/repo",
                "",
                true,
                Default::default(),
            )
            .unwrap(),
            http_client: Client::new(),
        };

        let app = create_router(state);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/public-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body_str = String::from_utf8_lossy(&body);
        assert_eq!(body_str.trim(), "test-key-1:abcd");

        // Missing key returns 404
        index
            .update_sharded_baseline_in_memory(CacheIndexRoot::new("test/repo", "ghcr.io"), vec![])
            .await;
        let empty_state = AppState {
            repo: "test/repo".to_string(),
            index,
            oci_client: create_tokio_reqwest_client(
                "ghcr.io",
                "test/repo",
                "",
                true,
                Default::default(),
            )
            .unwrap(),
            http_client: Client::new(),
        };
        let empty_app = create_router(empty_state);

        let missing_resp = empty_app
            .oneshot(
                Request::builder()
                    .uri("/public-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_status_endpoint() {
        let index = CacheIndex::with_config(
            CascadingProxyConfig {
                repo: "test/repo".to_string(),
                upstream_caches: vec!["https://cache.nixos.org".to_string()],
                baseline_ttl: Duration::from_secs(300),
                ..Default::default()
            },
            "",
        )
        .unwrap();
        let hash1 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let shard_id = calculate_shard_id(&hash1);
        let mut shard = ShardDataPayload::new(shard_id).unwrap();
        shard.entries.insert(
            hash1.clone(),
            IndexEntry {
                name: "pkg1".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta {
                    store_path: format!("/nix/store/{}-pkg1", hash1),
                    nar_basename: "pkg1.nar.xz".to_string(),
                    nar_hash:
                        "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                            .to_string(),
                    ..Default::default()
                },
                nar_digest: NarDigest::new_sha256(
                    "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
                )
                .unwrap(),
                nar_size: 100,
                added: "2026-08-28T00:00:00Z".to_string(),
                origin: None,
            },
        );

        let root = CacheIndexRoot::new("test/repo", "ghcr.io");
        index
            .update_sharded_baseline_in_memory(root, vec![shard])
            .await;

        let state = AppState {
            repo: "test/repo".to_string(),
            index,
            oci_client: create_tokio_reqwest_client(
                "ghcr.io",
                "test/repo",
                "",
                true,
                Default::default(),
            )
            .unwrap(),
            http_client: Client::new(),
        };

        let app = create_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/_status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let status_json: Value = from_slice(&body).unwrap();
        assert_eq!(status_json["remote_connected"], true);
        assert_eq!(status_json["registry"], "ghcr.io");
        assert_eq!(status_json["baseline_entries"], 1);
        assert_eq!(status_json["total_unique_entries"], 1);
        assert_eq!(status_json["index_entries"], 1);
        assert_eq!(status_json["repo"], "test/repo");
        assert_eq!(status_json["index_ttl"], 300);
        assert_eq!(status_json["upstream"][0], "https://cache.nixos.org");
    }

    #[tokio::test]
    async fn test_narinfo_hit_local_and_miss_upstream_fallback() {
        let upstream_server = MockServer::start().await;
        let upstream_url = upstream_server.uri();

        let index = CacheIndex::with_config(
            CascadingProxyConfig {
                repo: "test/repo".to_string(),
                upstream_caches: vec![upstream_url],
                ..Default::default()
            },
            "",
        )
        .unwrap();

        let local_hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let entry = IndexEntry {
            name: "local-pkg".to_string(),
            system: Some(SystemArch::X86_64Linux),
            narinfo_meta: NarInfoMeta {
                store_path: format!("/nix/store/{}-pkg", local_hash),
                nar_basename: "local.nar.xz".to_string(),
                nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .to_string(),
                ..Default::default()
            },
            nar_digest: NarDigest::new_sha256(
                "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
            )
            .unwrap(),
            nar_size: 1024,
            added: "2026-08-28T00:00:00Z".to_string(),
            origin: None,
        };
        let local_rendered = entry.to_narinfo_string();
        let shard_id = calculate_shard_id(&local_hash);
        let mut shard = ShardDataPayload::new(shard_id).unwrap();
        shard.entries.insert(local_hash.clone(), entry);

        let root = CacheIndexRoot::new("test/repo", "ghcr.io");
        index
            .update_sharded_baseline_in_memory(root, vec![shard])
            .await;

        let upstream_narinfo = "StorePath: /nix/store/11111111111111111111111111111111-pkg\nURL: nar/upstream.nar.xz\nNarHash: sha256:000\nNarSize: 10\n";
        Mock::given(method("GET"))
            .and(path("/11111111111111111111111111111111.narinfo"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/x-nix-narinfo")
                    .set_body_string(upstream_narinfo),
            )
            .mount(&upstream_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/22222222222222222222222222222222.narinfo"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&upstream_server)
            .await;

        let state = AppState {
            repo: "test/repo".to_string(),
            index,
            oci_client: create_tokio_reqwest_client(
                "ghcr.io",
                "test/repo",
                "",
                true,
                Default::default(),
            )
            .unwrap(),
            http_client: Client::new(),
        };

        let app = create_router(state);

        // 个人模式下，同一个未签名的私有命中必须被拒绝，且不能回源。
        let guarded = ReadHealth::monitor(app.clone(), "test:key".into());
        let rejected = get_response(&guarded, &format!("/private/{local_hash}.narinfo")).await;
        assert_eq!(rejected.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(status(&guarded, "/_status").await["integrity_error"], true);

        // 1. Local hit
        let local_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/{}.narinfo", local_hash))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(local_resp.status(), StatusCode::OK);
        let local_body = local_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(String::from_utf8_lossy(&local_body), local_rendered);

        // 2. Upstream fallback hit
        let upstream_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/11111111111111111111111111111111.narinfo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(upstream_resp.status(), StatusCode::OK);
        let upstream_body = upstream_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(String::from_utf8_lossy(&upstream_body), upstream_narinfo);

        // 3. Complete miss -> 404
        let miss_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/22222222222222222222222222222222.narinfo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(miss_resp.status(), StatusCode::NOT_FOUND);

        // 4. Invalid extension -> 404
        let invalid_resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/{}.notnarinfo", local_hash))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid_resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn upstream_failures_are_not_cache_misses() {
        let server = MockServer::start().await;
        let index = CacheIndex::with_config(
            CascadingProxyConfig {
                repo: "test/repo".into(),
                upstream_caches: vec![server.uri()],
                ..Default::default()
            },
            "",
        )
        .unwrap();
        index
            .update_sharded_baseline_in_memory(CacheIndexRoot::new("test/repo", "ghcr.io"), vec![])
            .await;
        let app = create_router(AppState {
            repo: "test/repo".into(),
            index,
            oci_client: create_tokio_reqwest_client(
                "ghcr.io",
                "test/repo",
                "",
                false,
                Default::default(),
            )
            .unwrap(),
            http_client: Client::new(),
        });
        Mock::given(method("GET"))
            .and(path("/nar/stats.nar.xz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"test".to_vec()))
            .mount(&server)
            .await;
        for uri in [
            "/private/33333333333333333333333333333333.narinfo",
            "/private/nar/stats.nar.xz",
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
        for (uri, expected) in [("/_status", 0), ("/nar/stats.nar.xz", 4), ("/_status", 4)] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            if uri == "/_status" {
                assert!(
                    String::from_utf8_lossy(&body).contains(&format!(r#""nar_bytes":{expected}"#))
                );
            } else {
                assert_eq!(body.len(), expected);
            }
        }
        // 临时错误重试两次，权限错误立即停止，范围错误保留实际大小。
        for (uri, status, attempts, expected) in [
            (
                "/33333333333333333333333333333333.narinfo",
                503,
                3,
                StatusCode::BAD_GATEWAY,
            ),
            ("/nar/forbidden.nar.xz", 403, 1, StatusCode::BAD_GATEWAY),
            (
                "/nar/range.nar.xz",
                416,
                1,
                StatusCode::RANGE_NOT_SATISFIABLE,
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(uri))
                .respond_with(
                    ResponseTemplate::new(status).insert_header("content-range", "bytes */5"),
                )
                .expect(attempts as u64)
                .mount(&server)
                .await;
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("range", "bytes=7-")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::RANGE_NOT_SATISFIABLE {
                assert_eq!(response.headers()["content-range"], "bytes */5");
            }
        }
    }

    #[tokio::test]
    async fn test_nar_streaming_and_fallback() {
        let oci_server = MockServer::start().await;
        let oci_host = oci_server.address().to_string();

        let upstream_server = MockServer::start().await;
        let upstream_url = upstream_server.uri();

        let index = CacheIndex::with_config(
            CascadingProxyConfig {
                registry: oci_host.clone(),
                repo: "test/repo".to_string(),
                upstream_caches: vec![upstream_url],
                ..Default::default()
            },
            "",
        )
        .unwrap();

        let local_hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let digest_str = "3733cd977ff8eb18b987357e22ced99f46097f31ecb239e878ae63760e83e4d5";
        let shard_id = calculate_shard_id(&local_hash);
        let mut shard = ShardDataPayload::new(shard_id).unwrap();
        shard.entries.insert(
            local_hash.clone(),
            IndexEntry {
                name: "local-pkg".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta {
                    store_path: format!("/nix/store/{}-pkg", local_hash),
                    nar_basename: format!("{}-local.nar.xz", local_hash),
                    nar_hash: format!("sha256:{}", digest_str),
                    ..Default::default()
                },
                nar_digest: NarDigest::new_sha256(digest_str).unwrap(),
                nar_size: 5,
                added: "2026-08-28T00:00:00Z".to_string(),
                origin: None,
            },
        );

        let root = CacheIndexRoot::new("test/repo", &oci_host);
        index
            .update_sharded_baseline_in_memory(root, vec![shard])
            .await;

        // Mock OCI Blob streaming
        Mock::given(method("GET"))
            .and(path(format!(
                "/v2/test/repo/nix-cache/blobs/sha256:{}",
                digest_str
            )))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-length", "5")
                    .set_body_bytes(b"HELLO"),
            )
            .mount(&oci_server)
            .await;

        // Mock Upstream NAR streaming
        Mock::given(method("GET"))
            .and(path("/nar/upstream.nar.xz"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-length", "5")
                    .set_body_bytes(b"WORLD"),
            )
            .mount(&upstream_server)
            .await;

        let state = AppState {
            repo: "test/repo".to_string(),
            index,
            oci_client: create_tokio_reqwest_client(
                &oci_host,
                "test/repo",
                "",
                false,
                Default::default(),
            )
            .unwrap(),
            http_client: Client::new(),
        };

        let app = create_router(state);

        // 1. Local NAR stream
        let local_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/nar/{}-local.nar.xz", local_hash))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(local_resp.status(), StatusCode::OK);
        assert_eq!(
            local_resp.headers().get("content-type").unwrap(),
            "application/x-xz"
        );
        let body = local_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, b"HELLO"[..]);

        // 2. Upstream NAR stream
        let upstream_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/nar/upstream.nar.xz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(upstream_resp.status(), StatusCode::OK);
        let body = upstream_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(body, b"WORLD"[..]);

        let miss_resp = app
            .oneshot(
                Request::builder()
                    .uri("/nar/nonexistent.nar.xz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(miss_resp.status(), StatusCode::NOT_FOUND);
    }
}
