//! 个人代理按调用、构建代理按整轮保留读取故障，防止并行请求的成功掩盖失败。
use super::journal::Journal;
use crate::nix::diagnostic::{Decision, Stage};
use crate::server::ServerCause;
use arc_swap::ArcSwapOption;
use error2::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    io::{self, ErrorKind},
    iter,
    sync::Arc,
};
use std::{fmt, panic::Location};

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
    NarInfo, PublicKey, StoreHash,
    error::nar_info_parse_error,
    lookup::NarRequest,
    signature::{OFFICIAL_KEY, fingerprint, verify_signature},
};
use scc::HashMap;

use super::error::{ProxyIndexError, proxy_index_error};
use crate::nix::{
    diagnostic::{Cause, Failures},
    exporter::ExportPhase,
};

// 只允许显式刷新成功后恢复。校验错误优先于普通断连，不能转为回源提示。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, strum::Display)]
pub enum Reason {
    #[strum(to_string = "GHCR 返回 HTTP {status}")]
    Registry {
        #[serde(with = "status_code")]
        status: StatusCode,
    },
    #[strum(to_string = "上游返回 HTTP {status}")]
    Upstream {
        #[serde(with = "status_code")]
        status: StatusCode,
    },
    #[strum(to_string = "读取响应正文失败")]
    Body,
    #[strum(to_string = "上游未返回请求的字节范围")]
    Range,
    #[strum(to_string = "远端连接失败")]
    Connection,
    #[strum(to_string = "远端请求超时")]
    Timeout,
    #[strum(to_string = "缓存完整性校验失败")]
    Integrity,
    #[strum(to_string = "narinfo 校验失败")]
    Narinfo,
    #[strum(to_string = "缓存路径已隔离")]
    Isolated,
    #[strum(to_string = "无法核实 GHCR 读取权限")]
    Archive,
    #[strum(to_string = "缓存服务不可用")]
    Unavailable,
}

mod status_code {
    use super::StatusCode;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    pub(super) fn serialize<S: Serializer>(
        status: &StatusCode,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u16(status.as_u16())
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        decoder: D,
    ) -> Result<StatusCode, D::Error> {
        StatusCode::from_u16(u16::deserialize(decoder)?).map_err(D::Error::custom)
    }
}

impl Reason {
    pub(super) fn integrity(self) -> bool {
        matches!(self, Self::Integrity | Self::Narinfo | Self::Range)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, strum::Display)]
pub(super) enum Phase {
    #[strum(to_string = "刷新索引")]
    Refresh,
    #[strum(to_string = "读取缓存")]
    Read,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct Failure {
    pub(super) phase: Phase,
    pub(super) reason: Reason,
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}失败，{}", self.phase, self.reason)
    }
}

#[derive(Clone, Default)]
pub(super) struct ReadHealth {
    // 构建代理的并发读取、后台导出与收尾共用一份私有诊断，个人代理不收集。
    pub(super) failures: Option<Arc<Failures>>,
    fault: Arc<ArcSwapOption<Failure>>,
    journal: Option<Arc<Journal>>,
    run: Option<Arc<str>>,
    private_key: Option<Arc<PublicKey>>,
    scoped: bool,
}

// 每条命令独占一个地址前缀。只共享数据缓存与下载名额，不共享故障。
#[derive(Clone, Default)]
struct Runs(Arc<HashMap<String, ReadHealth>>);

impl ProxyIndexError {
    pub(super) fn reason(&self) -> Reason {
        match self {
            Self::Remote { reason, .. } => *reason,
            Self::Integrity { .. } => Reason::Integrity,
            Self::Narinfo { .. } => Reason::Narinfo,
            Self::Archive { .. } => Reason::Archive,
            Self::Isolated { .. } => Reason::Isolated,
            Self::Unavailable { .. } => Reason::Unavailable,
        }
    }
}

/// 上游不能借用私有文件名。私有链接未命中时也不会回源。
fn deliverable(request: &NarRequest, private: bool) -> bool {
    private || !request.is_private_archive()
}

/// 普通只读模式只解析唯一的本地链接，其他字段和签名保留原文。
pub(super) fn passthrough(body: String, private: bool) -> Result<String, ProxyIndexError> {
    let mut urls = body.lines().filter_map(|line| {
        let (field, value) = line.split_once(':')?;
        (field.trim() == "URL").then_some(value.trim())
    });
    let raw = urls
        .next()
        .and_then(|value| value.strip_prefix("nar/"))
        .context(proxy_index_error::Integrity2)?;
    if urls.next().is_some() {
        return proxy_index_error::Integrity2.fail();
    }
    let request = NarRequest::parse(raw)
        .context(nar_info_parse_error::Value2)
        .context(proxy_index_error::Narinfo2)?;
    if !deliverable(&request, private) {
        return proxy_index_error::Integrity2.fail();
    }
    Ok(body)
}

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

    pub(super) fn monitor(router: Router, key: PublicKey, journal: Option<Arc<Journal>>) -> Router {
        Router::new()
            .fallback_service(router)
            .layer(middleware::from_fn(observe))
            .layer(Extension(Runs::default()))
            .layer(Extension(Self {
                private_key: Some(Arc::new(key)),
                journal,
                ..Self::default()
            }))
    }

    pub(super) fn status(&self) -> (bool, bool) {
        let fault = self.fault.load();
        (
            fault.is_none(),
            fault.as_ref().is_some_and(|f| f.reason.integrity()),
        )
    }

    pub(super) fn state(
        &self,
        remote: bool,
        global: Option<String>,
    ) -> (bool, bool, Option<String>, Option<Failure>) {
        let failure = self.fault.load().as_deref().copied();
        match failure {
            Some(f) => (false, f.reason.integrity(), Some(f.to_string()), Some(f)),
            None if self.scoped => (true, false, None, None),
            None => (remote, false, global, None),
        }
    }

    #[cfg(test)]
    pub(super) fn connected(&self, remote: bool) -> bool {
        (self.scoped || remote) && self.status().0
    }

    pub(super) fn refreshed(&self) {
        if !self.scoped {
            self.fault.store(None);
        }
    }

    #[track_caller]
    pub(super) fn failed(&self, error: &ProxyIndexError) {
        self.failed_at(Phase::Read, error);
    }

    #[track_caller]
    pub(super) fn failed_at(&self, phase: Phase, error: &ProxyIndexError) {
        let reason = error.reason();
        self.remember(phase, reason);
    }

    #[track_caller]
    pub(super) fn remember(&self, phase: Phase, reason: Reason) {
        let failure = Failure { phase, reason };
        self.fault.rcu(|current| match current {
            Some(first) if first.reason.integrity() || !reason.integrity() => current.clone(),
            _ => Some(Arc::new(failure)),
        });
        if let Some(journal) = &self.journal {
            journal.record(self.run.as_deref(), failure, Location::caller());
        }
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
        if let Err(error) = &verified {
            self.failed_read(ServerCause::NarinfoVerification);
            self.failed(error);
        }
        verified
    }

    fn verify_narinfo(
        &self,
        hash: &StoreHash,
        body: &str,
        private: bool,
    ) -> Result<String, ProxyIndexError> {
        let info = NarInfo::parse(body).context(proxy_index_error::Narinfo2)?;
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
        let request = NarRequest::try_from(info.nar_basename.clone())
            .context(nar_info_parse_error::Value2)
            .context(proxy_index_error::Narinfo2)?;
        if !deliverable(&request, private) {
            return proxy_index_error::Integrity2.fail();
        }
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
        let pinned = format!("URL: nar/{size}/{digest}/{}", request.name());
        Ok(info.to_narinfo_string().replacen(&url, &pinned, 1))
    }

    fn observe(&self, response: Response) -> Response {
        if response.status().is_server_error() && self.status().0 {
            self.failed_read(ServerCause::ServerError);
            self.remember(Phase::Read, Reason::Unavailable);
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
            if health.status().0 || corrupt && !health.status().1 {
                health.remember(
                    Phase::Read,
                    if corrupt {
                        Reason::Integrity
                    } else {
                        Reason::Body
                    },
                );
            }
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
        if id.is_empty() || id.len() > 64 || !id.bytes().all(|c| c.is_ascii_alphanumeric()) {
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
                journal: health.journal.clone(),
                run: Some(Arc::from(id)),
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
            None,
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
    fn metadata_failure_distinguishes_causes_without_recording_external_text() {
        let hash = StoreHash::parse("rp0k8bjpf5j3pqq5k0pw5kymqmp4fyql").unwrap();
        for (body, detail) in [
            ("NarSize: 1", "缺少必填字段"),
            ("NarSize: bad", "数值无效"),
            ("sentinel-secret", "行格式无效"),
        ] {
            let health = ReadHealth::default();
            let error = health.verify(&hash, body, false).unwrap_err();
            let message = error.to_string();
            assert!(message.contains(detail), "{message}");
            assert!(!message.contains("sentinel-secret"));
            assert_eq!(health.status(), (false, true));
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
