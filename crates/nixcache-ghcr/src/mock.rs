use error2::prelude::*;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use crossbeam_queue::SegQueue;
use futures_util::stream::BoxStream;
use http::{HeaderMap, HeaderValue, StatusCode};
use scc::HashMap as SccHashMap;
use tokio::sync::Notify;

use crate::{
    ContentDigest,
    error::TransportError,
    transport::{OciTransport, ResponseHeaders, collect_limited},
};

/// `None` 表示模拟请求没有可提取的摘要参数，由测试路由裁定响应。
fn extract_digest_param(url: &str) -> Option<String> {
    url.split('?').nth(1).and_then(|query| {
        for param in query.split('&') {
            if let Some(digest) = param.strip_prefix("digest=") {
                return Some(digest.to_string());
            }
        }
        None
    })
}

#[derive(Clone, Debug, Default)]
pub struct MockResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

#[derive(Clone, Default)]
pub struct MockTokenGate {
    entered: Arc<AtomicBool>,
    entered_notify: Arc<Notify>,
    released: Arc<AtomicBool>,
    release_notify: Arc<Notify>,
}

impl MockTokenGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn wait_until_entered(&self) {
        let notified = self.entered_notify.notified();
        let mut notified = std::pin::pin!(notified);
        notified.as_mut().enable();
        if !self.entered.load(Ordering::Acquire) {
            notified.await;
        }
    }

    pub fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.release_notify.notify_waiters();
    }

    async fn wait_until_released(&self) {
        let notified = self.release_notify.notified();
        let mut notified = std::pin::pin!(notified);
        notified.as_mut().enable();
        if !self.released.load(Ordering::Acquire) {
            notified.await;
        }
    }
}

#[derive(Clone)]
pub struct MockPutRequest {
    pub url: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

#[derive(Clone, Default)]
pub struct MockRouterTransport {
    pub call_count: Arc<AtomicUsize>,
    pub request_urls: Arc<SegQueue<(String, String)>>,
    pub responses: Arc<SccHashMap<(String, String), MockResponse>>,
    pub put_requests: Arc<SegQueue<MockPutRequest>>,
    pub delete_requests: Arc<SegQueue<String>>,
    pub sleep_durations: Arc<SegQueue<Duration>>,
    pub get_responses: Arc<SegQueue<MockResponse>>,
    pub manifest_responses: Arc<SegQueue<MockResponse>>,
    pub stored_blobs: Arc<SccHashMap<String, Bytes>>,
    pub stored_manifests: Arc<SccHashMap<String, (Bytes, String)>>,
    token_responses: Arc<SegQueue<Result<MockResponse, TransportError>>>,
    token_gate: Arc<std::sync::Mutex<Option<MockTokenGate>>>,
    panic_on_token: Arc<AtomicBool>,
}

impl MockRouterTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_route(&self, method: &str, url_suffix: &str, resp: MockResponse) {
        self.responses
            .upsert_sync((method.to_string(), url_suffix.to_string()), resp);
    }

    pub fn add_token_response(&self, response: MockResponse) {
        self.token_responses.push(Ok(response));
    }
    pub fn add_token_error(&self, error: TransportError) {
        self.token_responses.push(Err(error));
    }

    pub fn set_token_gate(&self, gate: MockTokenGate) {
        *self
            .token_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(gate);
    }

    pub fn set_panic_on_token(&self, panic: bool) {
        self.panic_on_token.store(panic, Ordering::Release);
    }

    fn record_request(&self, method: &str, url: &str) {
        self.call_count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_add(1))
            .expect("模拟请求次数");
        self.request_urls
            .push((method.to_string(), url.to_string()));
    }
}

impl OciTransport for MockRouterTransport {
    type BodyStream = BoxStream<'static, Result<Bytes, TransportError>>;

    async fn head(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError> {
        self.head_with_headers(url, headers)
            .await
            .attach()
            .map(|(s, _)| s)
    }

    async fn head_with_headers(
        &self,
        url: &str,
        _headers: HeaderMap,
    ) -> Result<(StatusCode, ResponseHeaders), TransportError> {
        self.record_request("HEAD", url);
        let path = url.split_once('?').map(|(p, _)| p).unwrap_or(url);
        let mut found = None;
        self.responses.iter_sync(|(m, suffix), resp| {
            if m == "HEAD" && path.ends_with(suffix) {
                found = Some((resp.status, resp.headers.clone()));
                false
            } else {
                true
            }
        });
        if let Some((status, raw)) = found {
            return Ok((
                status,
                ResponseHeaders::bounded(url, raw, u64::MAX).attach()?,
            ));
        }

        if let Some((_, digest)) = path.rsplit_once("/blobs/")
            && let Some(entry) = self.stored_blobs.get_sync(digest)
        {
            let mut headers = HeaderMap::new();
            headers.insert("Content-Length", HeaderValue::from(entry.get().len()));
            return Ok((
                StatusCode::OK,
                ResponseHeaders::bounded(url, headers, u64::MAX).attach()?,
            ));
        }

        if let Some((_, tag)) = path.rsplit_once("/manifests/")
            && let Some(entry) = self.stored_manifests.get_sync(tag)
        {
            let (_bytes, digest) = entry.get();
            let mut headers = HeaderMap::new();
            if let Ok(val) = HeaderValue::from_str(digest) {
                headers.insert("Docker-Content-Digest", val);
            }
            return Ok((
                StatusCode::OK,
                ResponseHeaders::bounded(url, headers, u64::MAX).attach()?,
            ));
        }

        Ok((
            StatusCode::NOT_FOUND,
            ResponseHeaders::bounded(url, HeaderMap::new(), u64::MAX).attach()?,
        ))
    }

    async fn get(
        &self,
        url: &str,
        _headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, ResponseHeaders, Bytes), TransportError> {
        self.record_request("GET", url);
        if url.contains("/manifests/")
            && let Some(response) = self.manifest_responses.pop()
        {
            return Ok((
                response.status,
                ResponseHeaders::bounded(url, response.headers, max_bytes).attach()?,
                response.body,
            ));
        }
        if let Some(response) = self.get_responses.pop() {
            return Ok((
                response.status,
                ResponseHeaders::bounded(url, response.headers, max_bytes).attach()?,
                response.body,
            ));
        }
        let path = url.split_once('?').map(|(p, _)| p).unwrap_or(url);

        if path.ends_with("/token") {
            if self.panic_on_token.load(Ordering::Acquire) {
                panic!("mock token transport panic");
            }
            let gate = self
                .token_gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(gate) = gate {
                gate.entered.store(true, Ordering::Release);
                gate.entered_notify.notify_waiters();
                gate.wait_until_released().await;
            }
            if let Some(response) = self.token_responses.pop() {
                let response = response.attach()?;
                let MockResponse {
                    status,
                    headers,
                    body: response_body,
                } = response;
                let body = collect_limited(
                    url,
                    max_bytes,
                    futures_util::stream::once(async move { Ok(response_body) }),
                )
                .await
                .attach()?;
                let headers = ResponseHeaders::bounded(url, headers, max_bytes).attach()?;
                return Ok((status, headers, body));
            }
        }

        let mut found = None;
        self.responses.iter_sync(|(m, suffix), resp| {
            if m == "GET" && url.ends_with(suffix) {
                found = Some((resp.status, resp.headers.clone(), resp.body.clone()));
                false
            } else {
                true
            }
        });
        if let Some(res) = found {
            let (status, headers, body) = res;
            let headers = ResponseHeaders::bounded(url, headers, max_bytes).attach()?;
            let body = collect_limited(
                url,
                max_bytes,
                futures_util::stream::once(async move { Ok(body) }),
            )
            .await
            .attach()?;
            return Ok((status, headers, body));
        }

        let mut found = None;
        self.responses.iter_sync(|(m, suffix), resp| {
            if m == "GET" && path.ends_with(suffix) {
                found = Some((resp.status, resp.headers.clone(), resp.body.clone()));
                false
            } else {
                true
            }
        });
        if let Some(res) = found {
            let (status, headers, body) = res;
            let headers = ResponseHeaders::bounded(url, headers, max_bytes).attach()?;
            let body = collect_limited(
                url,
                max_bytes,
                futures_util::stream::once(async move { Ok(body) }),
            )
            .await
            .attach()?;
            return Ok((status, headers, body));
        }

        if let Some((_, digest)) = path.rsplit_once("/blobs/")
            && let Some(entry) = self.stored_blobs.get_sync(digest)
        {
            let stored_body = entry.get().clone();
            let body = collect_limited(
                url,
                max_bytes,
                futures_util::stream::once(async move { Ok(stored_body) }),
            )
            .await
            .attach()?;
            return Ok((
                StatusCode::OK,
                ResponseHeaders::bounded(url, HeaderMap::new(), max_bytes).attach()?,
                body,
            ));
        }

        if let Some((_, tag)) = path.rsplit_once("/manifests/")
            && let Some(entry) = self.stored_manifests.get_sync(tag)
        {
            let (bytes, digest) = entry.get();
            let mut headers = HeaderMap::new();
            if let Ok(val) = HeaderValue::from_str(digest) {
                headers.insert("Docker-Content-Digest", val);
            }
            let body = collect_limited(
                url,
                max_bytes,
                futures_util::stream::once(async move { Ok(bytes.clone()) }),
            )
            .await
            .attach()?;
            return Ok((
                StatusCode::OK,
                ResponseHeaders::bounded(url, headers, max_bytes).attach()?,
                body,
            ));
        }

        if path.ends_with("/tags/list") {
            let mut tags = Vec::new();
            self.stored_manifests.iter_sync(|tag, _| {
                if !tag.starts_with("sha256:") {
                    tags.push(tag.clone());
                }
                true
            });
            tags.sort();
            tags.dedup();
            #[derive(serde::Serialize)]
            struct TagsResponse {
                name: &'static str,
                tags: Vec<String>,
            }
            let json = TagsResponse {
                name: "nix-cache",
                tags,
            };
            let bytes = Bytes::from(serde_json::to_vec(&json).expect("字符串列表可编码"));
            let body = collect_limited(
                url,
                max_bytes,
                futures_util::stream::once(async move { Ok(bytes) }),
            )
            .await
            .attach()?;
            return Ok((
                StatusCode::OK,
                ResponseHeaders::bounded(url, HeaderMap::new(), max_bytes).attach()?,
                body,
            ));
        }

        Ok((
            StatusCode::NOT_FOUND,
            ResponseHeaders::bounded(url, HeaderMap::new(), max_bytes).attach()?,
            Bytes::new(),
        ))
    }

    async fn stream(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, ResponseHeaders, Self::BodyStream), TransportError> {
        let (status, headers, bytes) = self.get(url, headers, max_bytes).await.attach()?;
        let stream: Self::BodyStream =
            Box::pin(futures_util::stream::once(async move { Ok(bytes) }));
        Ok((status, headers, stream))
    }

    async fn post(
        &self,
        url: &str,
        _headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.record_request("POST", url);
        let path = url.split_once('?').map(|(p, _)| p).unwrap_or(url);
        let mut found = None;
        self.responses.iter_sync(|(m, suffix), resp| {
            if m == "POST" && path.ends_with(suffix) {
                found = Some((resp.status, resp.headers.clone()));
                false
            } else {
                true
            }
        });
        if let Some((status, headers)) = found {
            Ok((status, headers))
        } else {
            let mut headers = HeaderMap::new();
            headers.insert(
                "Location",
                HeaderValue::from_static("/v2/test/repo/nix-cache/blobs/uploads/session-mock"),
            );
            Ok((StatusCode::ACCEPTED, headers))
        }
    }

    async fn put_bytes(
        &self,
        url: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<StatusCode, TransportError> {
        self.put_bytes_with_headers(url, headers, body)
            .await
            .attach()
            .map(|(status, _)| status)
    }

    async fn put_bytes_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.record_request("PUT", url);
        self.put_requests.push(MockPutRequest {
            url: url.to_string(),
            headers: headers.clone(),
            body: body.clone(),
        });

        if let Some(digest) = extract_digest_param(url) {
            self.stored_blobs.upsert_sync(digest, body.clone());
        }

        let path = url.split_once('?').map(|(p, _)| p).unwrap_or(url);

        if let Some((_, digest)) = path.rsplit_once("/blobs/")
            && digest.starts_with("sha256:")
        {
            self.stored_blobs
                .upsert_sync(digest.to_string(), body.clone());
        }

        if let Some((_, tag)) = path.rsplit_once("/manifests/") {
            let digest = ContentDigest::from_bytes(&body).to_string();
            self.stored_manifests
                .upsert_sync(tag.to_string(), (body.clone(), digest.clone()));
            self.stored_manifests
                .upsert_sync(digest.clone(), (body.clone(), digest));
        }

        let mut found = None;
        self.responses.iter_sync(|(m, suffix), resp| {
            if m == "PUT" && path.ends_with(suffix) {
                found = Some((resp.status, resp.headers.clone()));
                false
            } else {
                true
            }
        });
        Ok(found.unwrap_or((StatusCode::CREATED, HeaderMap::new())))
    }

    async fn delete(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError> {
        self.delete_with_headers(url, headers)
            .await
            .attach()
            .map(|(status, _)| status)
    }

    async fn delete_with_headers(
        &self,
        url: &str,
        _headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.record_request("DELETE", url);
        self.delete_requests.push(url.to_string());
        let path = url.split_once('?').map(|(p, _)| p).unwrap_or(url);

        let mut found = None;
        self.responses.iter_sync(|(m, suffix), resp| {
            if m == "DELETE" && path.ends_with(suffix) {
                found = Some((resp.status, resp.headers.clone()));
                false
            } else {
                true
            }
        });
        let (status, response_headers) = found.unwrap_or((StatusCode::ACCEPTED, HeaderMap::new()));
        Ok((status, response_headers))
    }

    async fn sleep(&self, duration: Duration) {
        self.sleep_durations.push(duration);
    }
}
