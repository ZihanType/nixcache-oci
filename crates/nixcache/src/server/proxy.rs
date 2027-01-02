use std::{
    num::NonZeroU64,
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
        header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use error2::prelude::*;
use futures_util::{Stream, TryStreamExt};
use nixcache_core::{Repository, StoreHash, diagnostic, lookup::NarRequest, runtime_debug, widen};
use nixcache_ghcr::{
    ContentDigest, OciClient, OciError, ReqwestTransport,
    error::transport_error,
    range::{ResponseSpan, range_headers, validate_partial},
};
use reqwest::{Client, Response as UpstreamResponse};
use serde::{Deserialize, Serialize};
use tokio::time::sleep;

use super::{
    download::{ArchiveHash, Disposition, Downloads, Source, THRESHOLD},
    error::{DownloadError, ProxyIndexError},
    health::{Failure, Phase, ReadHealth, Reason, passthrough},
};
use crate::{
    diagnostic::render,
    nix::{
        diagnostic::{Cause, Decision, Stage},
        exporter::ExportPhase,
    },
    server::{
        error::{ProxyError, proxy_error, proxy_index_error},
        index::CacheIndex,
    },
};

#[derive(Clone)]
pub struct AppState {
    pub repo: Repository,
    pub index: CacheIndex,
    pub oci_client: OciClient<ReqwestTransport>,
    pub http_client: Client,
}

// 只累计本次代理会话实际转发的归档正文，包括范围响应，不计元数据请求。
#[derive(Clone, Default)]
struct NarTraffic(Arc<AtomicU64>);

impl NarTraffic {
    // 常驻代理仅用此计数展示流量。达到上限后保持单调，不能回绕为零。
    fn observe(&self, bytes: u64) {
        self.0.update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            n.saturating_add(bytes)
        });
    }
}

#[derive(Serialize, Deserialize)]
struct StatusResponse {
    nar_bytes: u64,
    remote_connected: bool,
    integrity_error: bool,
    remote_error: Option<String>,
    failure: Option<Failure>,
    registry: String,
    repo: Repository,
    baseline_entries: usize,
    index_entries: usize,
    snapshot_digest: ContentDigest,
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
    if matches!(error, ProxyIndexError::Isolated { .. }) {
        return StatusCode::NOT_FOUND.into_response();
    }
    diagnostic!("读取缓存失败\n{}", render(error));
    if let Some(Extension(health)) = health {
        health.failed(error);
    }
    StatusCode::BAD_GATEWAY.into_response()
}

async fn serve_public_key(State(state): State<AppState>) -> impl IntoResponse {
    let key = state.index.public_key();
    (
        [(CONTENT_TYPE, "text/x-nix-public-key")],
        format!("{key}\n"),
    )
}

async fn serve_status(
    State(state): State<AppState>,
    Extension(traffic): Extension<NarTraffic>,
    health: Option<Extension<ReadHealth>>,
) -> impl IntoResponse {
    let (remote_connected, remote_error) = state.index.remote_status();
    let (remote_connected, integrity_error, remote_error, failure) = match health {
        Some(Extension(h)) => h.state(remote_connected, remote_error),
        None => (remote_connected, false, remote_error, None),
    };
    let (baseline_entries, index_entries) = state.index.counts();

    let status = StatusResponse {
        nar_bytes: traffic.0.load(Ordering::Relaxed),
        remote_connected,
        integrity_error,
        remote_error,
        failure,
        registry: state.oci_client.authority().to_string(),
        repo: state.repo.clone(),
        baseline_entries,
        index_entries,
        snapshot_digest: state.index.live.digest(),
        baseline_ttl: state.index.ttl.as_secs(),
        upstream: state.index.upstream_caches().to_vec(),
    };
    (StatusCode::OK, axum::Json(status))
}

#[derive(Serialize)]
#[serde(untagged)]
enum RefreshResponse {
    Success {
        refreshed: bool,
        entries: usize,
    },
    Failed {
        refreshed: bool,
        integrity_error: bool,
        error: String,
        failure: Failure,
    },
}

async fn handle_refresh(
    State(state): State<AppState>,
    health: Option<Extension<ReadHealth>>,
) -> impl IntoResponse {
    match state.index.force_refresh().await.attach() {
        Ok(count) => {
            if let Some(Extension(health)) = health {
                health.refreshed();
            }
            let res = RefreshResponse::Success {
                refreshed: true,
                entries: count,
            };
            (StatusCode::OK, axum::Json(res))
        }
        Err(e) => {
            if let Some(Extension(health)) = health {
                health.failed_at(Phase::Refresh, &e);
            }
            let res = RefreshResponse::Failed {
                refreshed: false,
                integrity_error: e.is_integrity(),
                error: e.to_string(),
                failure: Failure {
                    phase: Phase::Refresh,
                    reason: e.reason(),
                },
            };
            (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(res))
        }
    }
}

// 与 GHCR 读取采用同一退避间隔，连接及临时网关错误最多重试两次。正文开始后不重放。
async fn upstream(
    client: &Client,
    url: &str,
    headers: HeaderMap,
) -> Result<UpstreamResponse, ProxyError> {
    let mut delays = (1..).zip([250, 500]);
    loop {
        let result = client.get(url).headers(headers.clone()).send().await;
        let retry = match &result {
            Ok(resp) => matches!(resp.status().as_u16(), 502..=504 | 522 | 524),
            Err(error) => error.is_connect() || error.is_timeout() || error.is_request(),
        };
        if retry && let Some((attempt, delay)) = delays.next() {
            let trace = match result {
                Ok(response) => render(
                    &transport_error::HttpStatus2 {
                        status: response.status(),
                    }
                    .build(),
                ),
                Err(error) => render(&error.without_url().context(proxy_error::Upstream2)),
            };
            diagnostic!("重试上游请求 attempt={attempt}\n{trace}");
            sleep(Duration::from_millis(delay)).await;
        } else {
            return result
                .map_err(reqwest::Error::without_url)
                .context(proxy_error::Upstream2);
        }
    }
}

async fn serve_narinfo(
    State(state): State<AppState>,
    Path(hash_ext): Path<String>,
    private: Option<Extension<PrivateOnly>>,
    health: Option<Extension<ReadHealth>>,
) -> Response {
    #[expect(
        clippy::disallowed_methods,
        reason = "本路由对不合法的存储哈希统一返回 404，尚未发起任何查询"
    )]
    let Some(store_hash) = hash_ext
        .strip_suffix(".narinfo")
        .and_then(|raw| StoreHash::parse(raw).ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    // 全局索引读取失败时不能把私有路径哈希转发给上游。
    let result = match state.index.lookup(&store_hash).await.attach() {
        Ok(result) => result,
        Err(e) => return read_failure(health.as_ref(), &e),
    };
    let respond = |body: String, is_private| {
        let result = if let Some(Extension(health)) = &health {
            health.verify(&store_hash, &body, is_private).attach()
        } else {
            passthrough(body, is_private).attach()
        };
        let body = match result {
            Ok(verified) => verified,
            Err(error) => {
                diagnostic!("缓存元数据或签名校验失败\n{}", render(&error));
                return StatusCode::BAD_GATEWAY.into_response();
            }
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
        match upstream(&state.http_client, &upstream_url, HeaderMap::new())
            .await
            .attach()
        {
            Ok(resp) if resp.status() == StatusCode::OK => {
                let body = match resp
                    .text()
                    .await
                    .map_err(reqwest::Error::without_url)
                    .context(proxy_error::Upstream2)
                {
                    Ok(body) => body,
                    Err(error) => {
                        diagnostic!("读取上游 narinfo 正文失败\n{}", render(&error));
                        return read_failure(
                            health.as_ref(),
                            &proxy_index_error::Remote2 {
                                reason: Reason::Body,
                            }
                            .build(),
                        );
                    }
                };
                return respond(body, false);
            }
            Ok(resp) if resp.status() == StatusCode::NOT_FOUND => continue,
            Ok(resp) => {
                return read_failure(
                    health.as_ref(),
                    &proxy_index_error::Remote2 {
                        reason: Reason::Upstream {
                            status: resp.status(),
                        },
                    }
                    .build(),
                );
            }
            Err(error) => {
                diagnostic!("上游请求失败\n{}", render(&error));
                return StatusCode::BAD_GATEWAY.into_response();
            }
        }
    }

    StatusCode::NOT_FOUND.into_response()
}

fn copy_validators(source: &HeaderMap, dest: &mut HeaderMap) {
    for name in ["etag", "last-modified"] {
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

// 两类归档流都在交给 Axum 前用原始错误更新健康状态。响应头送出后不能再更改状态码。
fn monitored_body<E: Error2 + Send + Sync + 'static>(
    health: Option<&Extension<ReadHealth>>,
    stream: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
    classify: fn(&E) -> ProxyIndexError,
) -> Body {
    let health = health.cloned();
    Body::from_stream(stream.inspect_err(move |error| {
        diagnostic!("读取归档流失败\n{}", render(error));
        if let Some(Extension(health)) = &health {
            health.failed(&classify(error));
        }
    }))
}

// 首个缺段失败时还可以改变响应码。重试策略不能覆盖最终故障的原因。
fn download_failure(health: Option<&Extension<ReadHealth>>, failure: Disposition) -> Response {
    match failure {
        Disposition::NotFound => StatusCode::NOT_FOUND.into_response(),
        Disposition::Integrity => read_failure(health, &proxy_index_error::Integrity2.build()),
        Disposition::Retry(reason) => read_failure(health, &reason),
        Disposition::Unavailable => read_failure(health, &proxy_index_error::Unavailable2.build()),
    }
}

async fn segmented(
    downloads: &Downloads,
    health: Option<&Extension<ReadHealth>>,
    source: Source,
    expected: ArchiveHash,
    total: NonZeroU64,
    traffic: NarTraffic,
    content_type: &'static str,
) -> Response {
    let result = downloads
        .stream(source, expected, total, move |bytes| {
            traffic.observe(bytes);
        })
        .await
        .attach();
    let body = match result {
        Ok(stream) => monitored_body(health, stream, DownloadError::stream_failure),
        Err(error) => {
            let failure = error.disposition();
            if !matches!(failure, Disposition::NotFound) {
                diagnostic!("分段下载失败\n{}", render(&error));
            }
            return download_failure(health, failure);
        }
    };
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CONTENT_LENGTH, HeaderValue::from(total.get()));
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
    let Ok(archive) = NarRequest::parse(&nar_name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let nar_name = archive.name();
    let content_type_str = if nar_name.ends_with(".xz") {
        "application/x-xz"
    } else {
        "application/x-nix-nar"
    };

    // 私有命中直接转发 GHCR 数据流。
    let result = match state.index.find_nar(&archive).await.attach() {
        Ok(result) => result,
        Err(e) => return read_failure(health.as_ref(), &e),
    };
    if let Some(entry) = result {
        let digest = entry.nar_digest.clone();
        let size = entry.narinfo_meta.file_size.map(|n| n.get());
        let live = state.index.live.clone();
        // 只有构建代理保留读取故障。样本来自已验签的索引条目，不回显客户端请求路径。
        let diagnostic = health.as_ref().and_then(|health| {
            Some((
                health.failures.clone()?,
                entry.narinfo_meta.store_path.clone(),
            ))
        });
        // 常驻只读代理不保存复制历史。只有完整正文、匹配的闭包签名与 Nix 复制事件才能共同证明复用。
        let observe = move |response: Response| {
            if !live.observing() || response.status() != StatusCode::OK {
                return response;
            }
            let (parts, body) = response.into_parts();
            let mut remaining = size;
            let stream = body.into_data_stream().inspect_ok(move |chunk| {
                remaining = remaining.and_then(|n| n.checked_sub(widen(chunk.len())));
                if remaining == Some(0) {
                    live.record_delivery(&entry);
                }
            });
            Response::from_parts(parts, Body::from_stream(stream))
        };
        // 私有索引已记录压缩大小，无需为探测大小额外打开整包下载。
        if let Some(Extension(downloads)) = &downloads
            && !request.contains_key("range")
            && let Some(total) = size
                .and_then(NonZeroU64::new)
                .filter(|len| len.get() >= THRESHOLD)
            && let Some(expected) = ArchiveHash::parse(digest.as_str())
        {
            let source = Source::Private {
                client: Arc::new(state.oci_client.clone()),
                digest,
                index: state.index.clone(),
                name: archive,
            };
            return observe(
                segmented(
                    downloads,
                    health.as_ref(),
                    source,
                    expected,
                    total,
                    traffic,
                    content_type_str,
                )
                .await,
            );
        }
        let observed = diagnostic.as_ref().map(|(failures, path)| {
            failures.observe(
                &state.oci_client,
                Stage::ArchiveRead,
                ExportPhase::Background,
                0,
                path,
            )
        });
        let failed = move |error: &OciError| {
            if let Some((failures, path)) = &diagnostic {
                let outer = ProxyIndexError::from_read(error);
                let cause = Cause::new(Stage::ArchiveRead, outer.variant()).oci(error);
                failures.record(ExportPhase::Background, 0, Decision::Failed, cause, path);
            }
        };
        let client = observed.as_ref().unwrap_or(&state.oci_client);
        match client
            .blobs()
            .stream_range(&ContentDigest::from(&digest), &request)
            .await
            .attach()
        {
            Ok(resp) => {
                let status = resp.status();
                runtime_debug!("开始下载私有归档");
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

                copy_validators(resp.headers(), &mut headers);
                if let ResponseSpan::Partial(range) = resp.span() {
                    headers.insert(CONTENT_RANGE, range.content_range());
                }
                let stream = resp.into_stream().inspect_err(failed).inspect_ok(move |b| {
                    traffic.observe(widen(b.len()));
                });
                let body = monitored_body(health.as_ref(), stream, ProxyIndexError::from_read);
                return observe((status, headers, body).into_response());
            }
            Err(missing @ OciError::BlobNotFound { .. }) => {
                return match state.index.confirm_missing(&archive).await.attach() {
                    Ok(()) => StatusCode::NOT_FOUND.into_response(),
                    Err(error) => {
                        failed(&missing);
                        read_failure(health.as_ref(), &error)
                    }
                };
            }
            Err(OciError::BlobDownloadFailed {
                status: StatusCode::RANGE_NOT_SATISFIABLE,
                ..
            }) => {
                return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            }
            Err(error) => {
                failed(&error);
                if let Some(Extension(health)) = &health {
                    health.failed(&ProxyIndexError::from_read(&error));
                }
                // 底层错误可能带有临时签名地址，日志和状态都不暴露对象身份。
                diagnostic!("无法读取 GHCR 归档\n{}", render(&error));
                state
                    .index
                    .set_remote_status(false, Some("无法读取 GHCR 归档".into()));
            }
        }
        return StatusCode::BAD_GATEWAY.into_response();
    }

    // 私有归档文件名含 Store 哈希。即使条目已移除，也不能把旧下载链接转发给上游。
    if private.is_some() || archive.is_private_archive() {
        return StatusCode::NOT_FOUND.into_response();
    }
    for cache_url in state.index.upstream_caches() {
        let upstream_url = format!("{}/nar/{}", cache_url, nar_name);
        if let Some(Extension(downloads)) = &downloads
            && !request.contains_key("range")
            && let Some(total) = NonZeroU64::new(file_size).filter(|len| len.get() >= THRESHOLD)
            && let Some(expected) = ArchiveHash::parse(&format!("sha256:{file_digest}"))
        {
            let source = Source::Official(state.http_client.clone(), upstream_url);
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
        match upstream(&state.http_client, &upstream_url, range_headers(&request))
            .await
            .attach()
        {
            Ok(resp) if matches!(resp.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT) => {
                runtime_debug!("开始从上游下载归档");
                let status = resp.status();
                let mut headers = HeaderMap::new();
                let content_len = if status == StatusCode::PARTIAL_CONTENT {
                    let range = match validate_partial(&request, resp.headers()).attach() {
                        Ok(range) => range,
                        Err(error) => {
                            diagnostic!("上游响应范围无效\n{}", render(&error));
                            return read_failure(
                                health.as_ref(),
                                &proxy_index_error::Remote2 {
                                    reason: Reason::Range,
                                }
                                .build(),
                            );
                        }
                    };
                    headers.insert(CONTENT_RANGE, range.content_range());
                    Some(range.length())
                } else {
                    resp.content_length()
                };
                headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                if let Ok(val) = HeaderValue::from_str(content_type_str) {
                    headers.insert(CONTENT_TYPE, val);
                }
                if let Some(len) = content_len {
                    headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
                }

                copy_validators(resp.headers(), &mut headers);
                let stream = resp
                    .bytes_stream()
                    .map_err(|e| e.without_url().context(proxy_error::Upstream2))
                    .inspect_ok(move |b| {
                        traffic.observe(widen(b.len()));
                    });
                let body = monitored_body(health.as_ref(), stream, |_| {
                    proxy_index_error::Remote2 {
                        reason: Reason::Body,
                    }
                    .build()
                });
                return (status, headers, body).into_response();
            }
            Ok(resp) if resp.status() == StatusCode::NOT_FOUND => continue,
            Ok(resp) if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE => {
                let mut headers = HeaderMap::new();
                copy_validators(resp.headers(), &mut headers);
                // 416 仅说明请求窗口不可用，保留上游的实际总长提示。
                if let Some(value) = resp.headers().get(CONTENT_RANGE) {
                    headers.insert(CONTENT_RANGE, value.clone());
                }
                return (resp.status(), headers).into_response();
            }
            Ok(resp) => {
                return read_failure(
                    health.as_ref(),
                    &proxy_index_error::Remote2 {
                        reason: Reason::Upstream {
                            status: resp.status(),
                        },
                    }
                    .build(),
                );
            }
            Err(error) => {
                diagnostic!("上游请求失败\n{}", render(&error));
                return StatusCode::BAD_GATEWAY.into_response();
            }
        }
    }

    StatusCode::NOT_FOUND.into_response()
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, time::Duration};

    use axum::http::Request;
    use http_body_util::BodyExt;
    use nixcache_core::{
        IndexEntry, IndexEntryFields, NarDigest, NarInfoFields, NarInfoMeta, OriginMetadata,
        StoreHash, SystemArch, json::from_slice,
    };
    use nixcache_ghcr::reader;
    use tower::ServiceExt;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    use super::*;

    #[test]
    fn exhausted_segment_retries_keep_the_health_reason_before_headers() {
        for (reason, expected) in [
            (proxy_index_error::Unavailable2.build(), (false, false)),
            (proxy_index_error::Integrity2.build(), (false, true)),
        ] {
            let health = Extension(ReadHealth::default());
            let response = download_failure(Some(&health), Disposition::Retry(reason));
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(health.status(), expected);
        }
        let health = Extension(ReadHealth::default());
        assert_eq!(
            download_failure(Some(&health), Disposition::NotFound).status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(health.status(), (true, false));
    }

    use nixcache_ghcr::RegistryCredentials;

    use crate::server::{index::CacheIndex, live::LiveIndex};

    fn fixture(upstream: Vec<String>, entries: HashMap<StoreHash, IndexEntry>) -> CacheIndex {
        CacheIndex::new(
            LiveIndex::fixture(
                "test-key-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                entries,
            ),
            upstream,
            Duration::from_secs(300),
        )
    }

    fn plain_router(upstream: String) -> Router {
        let index = fixture(vec![upstream], HashMap::new());
        create_router(AppState {
            repo: "test/repo".parse().unwrap(),
            index,
            oci_client: reader(
                "ghcr.io",
                &"test/repo".parse().unwrap(),
                RegistryCredentials::anonymous(),
                Default::default(),
            )
            .unwrap(),
            http_client: Client::builder().http1_only().build().unwrap(),
        })
        .layer(Extension(Downloads::new(None)))
    }

    fn personal_router(upstream: String) -> Router {
        ReadHealth::monitor(
            plain_router(upstream),
            "test:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                .parse()
                .unwrap(),
            None,
        )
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

    async fn status(router: &Router, path: &str) -> StatusResponse {
        let response = get_response(router, path).await;
        assert_eq!(response.status(), StatusCode::OK);
        from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    #[tokio::test]
    async fn unusable_upstream_links_fail_before_delivery() {
        let server = MockServer::start().await;
        let body = include_str!("../nix/bun.narinfo").replace(".nar.zst", ".nar@origin.zst");
        let uri = "/rp0k8bjpf5j3pqq5k0pw5kymqmp4fyql.narinfo";
        Mock::given(method("GET"))
            .and(path(uri))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.clone()))
            .expect(2)
            .mount(&server)
            .await;
        let router = personal_router(server.uri());
        assert_eq!(
            get_response(&router, uri).await.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            get_response(&router, "/nar/bun.nar@origin.zst")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get_response(&plain_router(server.uri()), uri)
                .await
                .status(),
            StatusCode::BAD_GATEWAY
        );
        let reserved = "URL: nar/00000000000000000000000000000000.nar.zst\n";
        assert!(passthrough(reserved.to_owned(), false).is_err());
        assert_eq!(passthrough(reserved.to_owned(), true).unwrap(), reserved);
        assert!(passthrough("URL: nar/a.nar\nURL: nar/b.nar\n".to_owned(), false).is_err());
    }

    #[tokio::test]
    async fn range_header_matches_the_body_delivered_to_the_client() {
        for (status, raw, body, expected) in [
            (200, "bytes 0-2/6", "abcdef", None),
            (206, "bytes 000-002/006", "abc", Some("bytes 0-2/6")),
            (416, "bytes */6", "", Some("bytes */6")),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/nar/test.nar.xz"))
                .and(header("range", "bytes=0-2"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("content-range", raw)
                        .insert_header("etag", "\"cache\"")
                        .set_body_string(body),
                )
                .expect(1)
                .mount(&server)
                .await;
            let request = Request::builder()
                .uri("/nar/test.nar.xz")
                .header("range", "bytes=0-2")
                .body(Body::empty())
                .unwrap();
            let response = plain_router(server.uri()).oneshot(request).await.unwrap();
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                response
                    .headers()
                    .get(CONTENT_RANGE)
                    .map(|v| v.to_str().unwrap()),
                expected
            );
            assert_eq!(response.headers()["etag"], "\"cache\"");
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                body
            );
        }
    }

    #[tokio::test]
    async fn truncated_upstream_reaches_the_guard() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes("short"))
            .expect(1)
            .mount(&server)
            .await;
        let router = personal_router(server.uri());
        let data = get_response(
            &router,
            "/nar/40938644/19q9ivlwbpdbhbbchmssmqdwaip806p9rhnm68hh0b25hb4jr7mk/test.nar.xz",
        )
        .await;
        assert!(data.into_body().collect().await.is_err());
        assert!(status(&router, "/_status").await.integrity_error);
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
        let url = bun_url(&personal_router(server.uri())).await;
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
        let response = get_response(&personal_router(server.uri()), &url).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_LENGTH], "40938644");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_cache_info_endpoint() {
        let index = fixture(Vec::new(), HashMap::new());
        let state = AppState {
            repo: "test/repo".parse().unwrap(),
            index,
            oci_client: reader(
                "ghcr.io",
                &"test/repo".parse().unwrap(),
                RegistryCredentials::anonymous(),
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
    async fn test_public_key_endpoint() {
        let index = fixture(Vec::new(), HashMap::new());
        let state = AppState {
            repo: "test/repo".parse().unwrap(),
            index: index.clone(),
            oci_client: reader(
                "ghcr.io",
                &"test/repo".parse().unwrap(),
                RegistryCredentials::anonymous(),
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
        assert_eq!(
            body_str.trim(),
            "test-key-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
        );
    }

    #[tokio::test]
    async fn test_status_endpoint() {
        let hash1 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let mut entries = HashMap::new();
        entries.insert(
            hash1.clone(),
            IndexEntry::try_from(IndexEntryFields {
                manifest: None,
                name: "pkg1".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta::from(NarInfoFields::new(
                    format!("/nix/store/{}-pkg1", hash1).parse().unwrap(),
                    "pkg1.nar.xz".parse().unwrap(),
                    "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                        .parse()
                        .unwrap(),
                )),
                nar_digest: NarDigest::new_sha256(
                    "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
                )
                .unwrap(),
                nar_size: 100.try_into().unwrap(),
                added: "2026-08-28T00:00:00Z".parse().unwrap(),
                origin: Some(OriginMetadata {
                    run_id: 1.try_into().unwrap(),
                    run_attempt: 1.try_into().unwrap(),
                    runner_id: "test".parse().unwrap(),
                    job_id: "build".parse().unwrap(),
                }),
            })
            .unwrap(),
        );

        let index = fixture(vec!["https://cache.nixos.org".into()], entries);
        let state = AppState {
            repo: "test/repo".parse().unwrap(),
            index,
            oci_client: reader(
                "ghcr.io",
                &"test/repo".parse().unwrap(),
                RegistryCredentials::anonymous(),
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
        let status_json: StatusResponse = from_slice(&body).unwrap();
        assert!(status_json.remote_connected);
        assert_eq!(status_json.registry, "ghcr.io");
        assert_eq!(status_json.baseline_entries, 1);
        assert_eq!(status_json.index_entries, 1);
        assert_eq!(status_json.repo, "test/repo");
        assert_eq!(status_json.baseline_ttl, 300);
        assert_eq!(status_json.upstream[0], "https://cache.nixos.org");
    }

    #[tokio::test]
    async fn test_narinfo_hit_local_and_miss_upstream_fallback() {
        let upstream_server = MockServer::start().await;
        let upstream_url = upstream_server.uri();

        let local_hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let entry = IndexEntry::try_from(IndexEntryFields {
            manifest: None,
            name: "local-pkg".to_string(),
            system: Some(SystemArch::X86_64Linux),
            narinfo_meta: NarInfoMeta::from(NarInfoFields::new(
                format!("/nix/store/{}-local-pkg", local_hash)
                    .parse()
                    .unwrap(),
                "local.nar.xz".parse().unwrap(),
                "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .parse()
                    .unwrap(),
            )),
            nar_digest: NarDigest::new_sha256(
                "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
            )
            .unwrap(),
            nar_size: 1024.try_into().unwrap(),
            added: "2026-08-28T00:00:00Z".parse().unwrap(),
            origin: Some(OriginMetadata {
                run_id: 1.try_into().unwrap(),
                run_attempt: 1.try_into().unwrap(),
                runner_id: "test".parse().unwrap(),
                job_id: "build".parse().unwrap(),
            }),
        })
        .unwrap();
        let local_rendered = entry.to_narinfo_string();
        let index = fixture(
            vec![upstream_url],
            HashMap::from([(local_hash.clone(), entry)]),
        );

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
            repo: "test/repo".parse().unwrap(),
            index,
            oci_client: reader(
                "ghcr.io",
                &"test/repo".parse().unwrap(),
                RegistryCredentials::anonymous(),
                Default::default(),
            )
            .unwrap(),
            http_client: Client::new(),
        };

        let app = create_router(state);

        // 个人模式下，同一个未签名的私有命中必须被拒绝，且不能回源。
        let guarded = ReadHealth::monitor(
            app.clone(),
            "test:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                .parse()
                .unwrap(),
            None,
        );
        let rejected = get_response(&guarded, &format!("/private/{local_hash}.narinfo")).await;
        assert_eq!(rejected.status(), StatusCode::BAD_GATEWAY);
        assert!(status(&guarded, "/_status").await.integrity_error);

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
        let index = fixture(vec![server.uri()], HashMap::new());
        let app = create_router(AppState {
            repo: "test/repo".parse().unwrap(),
            index,
            oci_client: reader(
                "ghcr.io",
                &"test/repo".parse().unwrap(),
                RegistryCredentials::anonymous(),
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
                .expect(u64::try_from(attempts).expect("测试请求次数为正"))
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

        let local_hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let digest_str = "3733cd977ff8eb18b987357e22ced99f46097f31ecb239e878ae63760e83e4d5";
        let mut entries = HashMap::new();
        entries.insert(
            local_hash.clone(),
            IndexEntry::try_from(IndexEntryFields {
                manifest: None,
                name: "local-pkg".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta::from(NarInfoFields::new(
                    format!("/nix/store/{}-local-pkg", local_hash)
                        .parse()
                        .unwrap(),
                    format!("{}-local.nar.xz", local_hash).parse().unwrap(),
                    format!("sha256:{}", digest_str).parse().unwrap(),
                )),
                nar_digest: NarDigest::new_sha256(digest_str).unwrap(),
                nar_size: 5.try_into().unwrap(),
                added: "2026-08-28T00:00:00Z".parse().unwrap(),
                origin: Some(OriginMetadata {
                    run_id: 1.try_into().unwrap(),
                    run_attempt: 1.try_into().unwrap(),
                    runner_id: "test".parse().unwrap(),
                    job_id: "build".parse().unwrap(),
                }),
            })
            .unwrap(),
        );

        let index = fixture(vec![upstream_url], entries);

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
            repo: "test/repo".parse().unwrap(),
            index,
            oci_client: reader(
                &oci_host,
                &"test/repo".parse().unwrap(),
                RegistryCredentials::anonymous(),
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
