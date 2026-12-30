//! 个人代理按调用、构建代理按整轮保留读取故障，防止并行请求的成功掩盖失败。
use crate::nix::diagnostic::{Decision, Stage};
use crate::server::ServerCause;
use error2::prelude::*;
use nixcache_core::PublicKey;
use std::{
    error::Error,
    io::{self, ErrorKind},
    iter,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use axum::{
    Extension, Router,
    body::Body,
    extract::Request,
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;
use nixcache_core::{
    NarInfo, StoreHash,
    signature::{OFFICIAL_KEY, fingerprint, verify_signature},
};
use scc::HashMap;

use super::error::{ProxyIndexError, proxy_index_error};
use crate::nix::{
    diagnostic::{Cause, Failures},
    exporter::ExportPhase,
};

// 只允许显式刷新成功后恢复。校验错误优先于普通断连，不能转为回源提示。
const HEALTHY: u8 = 0;
const UNAVAILABLE: u8 = 1;
const CORRUPT: u8 = 2;

#[derive(Clone, Default)]
pub(super) struct ReadHealth {
    // 构建代理的并发读取、后台导出与收尾共用一份私有诊断，个人代理不收集。
    pub(super) failures: Option<Arc<Failures>>,
    fault: Arc<AtomicU8>,
    private_key: Option<Arc<PublicKey>>,
    scoped: bool,
}

// 每条命令独占一个地址前缀。只共享数据缓存与下载名额，不共享故障。
#[derive(Clone, Default)]
struct Runs(Arc<HashMap<String, ReadHealth>>);

impl ReadHealth {
    // 本轮代理的所有读取共用一份状态，不允许通过手动刷新或其他地址前缀重置。
    pub(super) fn build(key: &PublicKey) -> Self {
        Self {
            failures: Some(Arc::default()),
            private_key: Some(Arc::new(key.clone())),
            scoped: true,
            ..Self::default()
        }
    }

    pub(super) fn monitor_build(&self, router: Router) -> Router {
        let health = self.clone();
        router
            .layer(middleware::map_response(move |response: Response| {
                let observed = health.observe(response);
                async move { observed }
            }))
            .layer(Extension(self.clone()))
    }

    pub(super) fn monitor(router: Router, key: PublicKey) -> Router {
        Router::new()
            .fallback_service(router)
            .layer(middleware::from_fn(observe))
            .layer(Extension(Runs::default()))
            .layer(Extension(Self {
                private_key: Some(Arc::new(key)),
                ..Self::default()
            }))
    }

    pub(super) fn status(&self) -> (bool, bool) {
        let value = self.fault.load(Ordering::Relaxed);
        (value == HEALTHY, value == CORRUPT)
    }

    pub(super) fn connected(&self, remote: bool) -> bool {
        // 一次调用有独立的强制刷新和读取记录。全局连接状态可能由其他命令更新。
        (self.scoped || remote) && self.status().0
    }

    pub(super) fn refreshed(&self) {
        if !self.scoped {
            self.fault.store(HEALTHY, Ordering::Relaxed);
        }
    }

    pub(super) fn failed(&self, error: &ProxyIndexError) {
        let fault = if matches!(error, ProxyIndexError::Integrity { .. }) {
            CORRUPT
        } else {
            UNAVAILABLE
        };
        self.fault.fetch_max(fault, Ordering::Relaxed);
    }

    // 没有可投影的 OCI 来源时，仍要解释空捕获为何被整轮读取健康检查拒绝。
    fn failed_read(&self, reason: ServerCause) {
        if let Some(failures) = &self.failures {
            failures.record(
                ExportPhase::Background,
                0,
                Decision::Failed,
                Cause::new(Stage::ReadHealth, reason),
                "",
            );
        }
    }

    // Nix 可能把无效签名当作没有替代品。提前将它记为不可降级的故障。
    pub(super) fn verify(
        &self,
        hash: &StoreHash,
        body: &str,
        private: bool,
    ) -> Result<String, ProxyIndexError> {
        let verified = self.verify_narinfo(hash, body, private).attach();
        if verified.is_err() {
            self.failed_read(ServerCause::NarinfoVerification);
            self.fault.store(CORRUPT, Ordering::Relaxed);
        }
        verified
    }

    fn verify_narinfo(
        &self,
        hash: &StoreHash,
        body: &str,
        private: bool,
    ) -> Result<String, ProxyIndexError> {
        let info = NarInfo::parse(body).map_err(|_| proxy_index_error::Integrity2.build())?;
        let key = if private {
            self.private_key
                .as_deref()
                .context(proxy_index_error::Integrity2)?
        } else {
            &OFFICIAL_KEY
        };
        if info.store_path.hash() != hash {
            return proxy_index_error::Integrity2.fail();
        }
        let message = fingerprint(
            &info.store_path,
            &info.nar_hash,
            info.nar_size,
            &info.references,
        );
        verify_signature(key, &message, &info.signatures).context(proxy_index_error::Integrity2)?;
        if private {
            return Ok(info.to_narinfo_string());
        }
        // 把压缩摘要和大小放入本地 URL，代理重启后仍可使用 Nix 缓存的 narinfo。
        let digest = info
            .file_hash
            .as_ref()
            .context(proxy_index_error::Integrity2)?
            .nix32();
        let size = info.file_size.context(proxy_index_error::Integrity2)?;
        let url = format!("URL: {}", info.url());
        let pinned = format!("URL: nar/{size}/{digest}/{}", info.nar_basename);
        Ok(info.to_narinfo_string().replacen(&url, &pinned, 1))
    }

    fn observe(&self, response: Response) -> Response {
        if response.status().is_server_error() {
            if self.status().0 {
                self.failed_read(ServerCause::ServerError);
            }
            self.fault.fetch_max(UNAVAILABLE, Ordering::Relaxed);
        }
        if !response.status().is_success() {
            return response;
        }
        // 响应头可能已经交付。只观察流的错误，不缓冲整份归档。
        let health = self.clone();
        let (parts, body) = response.into_parts();
        let stream = body.into_data_stream().inspect_err(move |err| {
            // 下载和 OCI 错误在交给 Axum 前已经分类。这里只补记框架和 I/O 故障。
            let corrupt = iter::successors(err.source(), |&e| e.source()).any(|source| {
                source
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == ErrorKind::InvalidData)
            });
            health.fault.fetch_max(
                if corrupt { CORRUPT } else { UNAVAILABLE },
                Ordering::Relaxed,
            );
        });
        Response::from_parts(parts, Body::from_stream(stream))
    }
}

async fn observe(
    Extension(mut health): Extension<ReadHealth>,
    Extension(runs): Extension<Runs>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(rest) = request.uri().path().strip_prefix("/_runs/") {
        let Some((id, endpoint)) = rest.split_once('/') else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric()) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if endpoint == "_close" && request.method() == Method::DELETE {
            runs.0.remove_sync(id);
            return StatusCode::NO_CONTENT.into_response();
        }
        // 只有显式的刷新可以建立本次状态。服务重启或调用结束后，旧钩子必须拒绝构建。
        if endpoint == "_refresh" && request.method() == Method::POST {
            let run = ReadHealth {
                private_key: health.private_key.clone(),
                scoped: true,
                ..ReadHealth::default()
            };
            let _ = runs.0.insert_sync(id.to_owned(), run);
        }
        let Some(run) = runs.0.read_sync(id, |_, h| h.clone()) else {
            return StatusCode::GONE.into_response();
        };
        let Ok(uri) = format!("/{endpoint}").parse() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        health = run;
        *request.uri_mut() = uri;
        request.extensions_mut().insert(health.clone());
    }
    let path = request.uri().path();
    let reading = path.ends_with(".narinfo") || path.contains("/nar/");
    let response = next.run(request).await;
    if reading {
        health.observe(response)
    } else {
        response
    }
}

#[cfg(test)]
mod tests {
    use axum::routing::{get, post};
    use futures_util::stream;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn refresh_and_cleanup_are_scoped_to_one_command() {
        let app = Router::new()
            .route(
                "/_refresh",
                post(|Extension(h): Extension<ReadHealth>| async move {
                    h.refreshed();
                }),
            )
            .route("/bad.narinfo", get(|| async { StatusCode::BAD_GATEWAY }))
            .route(
                "/_status",
                get(|Extension(h): Extension<ReadHealth>| async move {
                    if h.connected(false) {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }),
            );
        let app = ReadHealth::monitor(
            app,
            "test:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                .parse()
                .unwrap(),
        );
        let call = |method: Method, url: &str| {
            app.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(url)
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        for (method, url, expected) in [
            (Method::POST, "/_runs/A/_refresh", 200),
            (Method::GET, "/_runs/A/bad.narinfo", 502),
            (Method::POST, "/_runs/B/_refresh", 200),
            (Method::POST, "/_refresh", 200),
            (Method::GET, "/_runs/A/_status", 503),
            (Method::GET, "/_runs/B/_status", 200),
            (Method::DELETE, "/_runs/A/_close", 204),
            (Method::GET, "/_runs/A/_status", 410),
        ] {
            assert_eq!(call(method, url).await.unwrap().status(), expected, "{url}");
        }
    }

    #[test]
    fn official_metadata_pins_compressed_hash_and_rejects_bad_signatures() {
        let body = include_str!("../nix/bun.narinfo");
        let hash = &StoreHash::parse("rp0k8bjpf5j3pqq5k0pw5kymqmp4fyql").unwrap();
        let health = ReadHealth::default();
        let verified = health.verify(hash, body, false).unwrap();
        let info = NarInfo::parse(body).unwrap();
        let file = info.file_hash.as_ref().unwrap().nix32();
        assert!(verified.contains(&format!(
            "URL: nar/{}/{file}/{}",
            info.file_size.unwrap(),
            info.nar_basename
        )));
        assert!(
            health
                .verify(
                    hash,
                    &body.replace("NarSize: 107519848", "NarSize: 100"),
                    false
                )
                .is_err()
        );
        assert_eq!(health.status(), (false, true));
        assert!(health.verify(hash, body, true).is_err());
    }

    #[tokio::test]
    async fn errors_survive_parallel_success_until_refresh() {
        let health = ReadHealth::default();
        let _ = health.observe(StatusCode::NOT_FOUND.into_response());
        assert_eq!(health.status(), (true, false));
        let _ = health.observe(StatusCode::BAD_GATEWAY.into_response());
        let _ = health.observe(StatusCode::OK.into_response());
        assert_eq!(health.status(), (false, false));
        health.refreshed();
        assert_eq!(health.status(), (true, false));
        for kind in [ErrorKind::ConnectionReset, ErrorKind::InvalidData] {
            let body = Body::from_stream(stream::iter([Err::<String, _>(io::Error::from(kind))]));
            let response = health.observe(Response::new(body));
            assert!(response.into_body().collect().await.is_err());
            assert_eq!(health.status(), (false, kind == ErrorKind::InvalidData));
        }
        let _ = health.observe(StatusCode::BAD_GATEWAY.into_response());
        assert_eq!(health.status(), (false, true));
    }
}
