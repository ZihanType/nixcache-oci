use std::{
    env,
    error::Error,
    io::Error as IoError,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt, stream::BoxStream};
use http::{
    HeaderMap, HeaderValue, StatusCode,
    header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, LOCATION, RANGE},
};
use nixcache_oci::{
    MetadataCacheStats, OciClient, OciDriver, OciError, OciReadLimits, OciTransport,
    RegistryCredentials, RegistryKind, TransportError, UploadChunkResponse, check_content_length,
    collect_limited, parse_range_header,
};
use reqwest::{Body, Client, redirect::Policy};
use tokio::time::sleep;

use crate::{
    metadata_cache::{MetadataDiskCache, RequestKind},
    upload_journal::UploadJournal,
};

fn map_reqwest_error(err: reqwest::Error) -> TransportError {
    if err.is_timeout() {
        TransportError::Timeout {
            duration: Duration::from_secs(0),
        }
    } else if let Some(status) = err.status() {
        TransportError::HttpStatus {
            status,
            message: Some(err.to_string()),
        }
    } else if matches!(
        err.source()
            .and_then(|e| e.downcast_ref::<TransportError>()),
        Some(TransportError::RequestBudgetExhausted)
    ) {
        TransportError::RequestBudgetExhausted
    } else if err.is_builder() || err.is_redirect() {
        TransportError::InvalidUri {
            url: err.url().map(|u| u.to_string()).unwrap_or_default(),
            reason: "Reqwest builder or redirect error",
        }
    } else {
        let endpoint = err
            .url()
            .map(|u| u.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        TransportError::ConnectionFailed {
            endpoint,
            source: IoError::other(err.to_string()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReqwestTransport {
    client: Client,
    journal: Option<UploadJournal>,
    budget: Option<Arc<AtomicUsize>>,
    metadata_cache: Option<Arc<MetadataDiskCache>>,
}

fn reserve(budget: &AtomicUsize) -> bool {
    let mut remaining = budget.load(Ordering::Relaxed);
    while remaining > 0 {
        match budget.compare_exchange_weak(
            remaining,
            remaining - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(value) => remaining = value,
        }
    }
    false
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            client,
            journal: None,
            budget: None,
            metadata_cache: None,
        }
    }
}

impl ReqwestTransport {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            journal: None,
            budget: None,
            metadata_cache: None,
        }
    }

    /// 统计任务可按剩余额度缩小下一批请求，实际扣减仍由传输层原子执行。
    pub fn remaining_requests(&self) -> Option<usize> {
        self.budget
            .as_ref()
            .map(|budget| budget.load(Ordering::Relaxed))
    }

    /// 只读统计专用。令牌、分页、HEAD、重试及重定向共用请求预算。
    pub fn inventory(limit: usize) -> Result<Self, TransportError> {
        let budget = Arc::new(AtomicUsize::new(limit));
        let redirects = budget.clone();
        let client = Client::builder()
            // 每次尝试包括重定向和读取整个元数据正文。
            .timeout(Duration::from_secs(90))
            .redirect(Policy::custom(move |attempt| {
                if attempt.url().scheme() != "https" || attempt.previous().len() > 5 {
                    attempt.error("redirect rejected")
                } else if !reserve(&redirects) {
                    attempt.error(TransportError::RequestBudgetExhausted)
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .map_err(map_reqwest_error)?;
        let mut transport = Self::new(client);
        transport.budget = Some(budget);
        Ok(transport)
    }

    async fn bounded_read(
        &self,
        url: &str,
        headers: HeaderMap,
        limit: Option<u64>,
    ) -> Result<(StatusCode, HeaderMap, Bytes), TransportError> {
        let mut attempt = 0;
        loop {
            if let Some(budget) = &self.budget
                && !reserve(budget)
            {
                return Err(TransportError::RequestBudgetExhausted);
            }
            attempt += 1;
            let result = self.read_once(url, headers.clone(), limit).await;
            if self.budget.is_none() {
                return result;
            }
            let wait = match &result {
                Ok((status, h, _)) if matches!(status.as_u16(), 429 | 502..=504 | 522 | 524) => {
                    if attempt == 3 {
                        return Err(TransportError::HttpStatus {
                            status: *status,
                            message: None,
                        });
                    }
                    h.get("retry-after")
                        .and_then(|s| s.to_str().ok()?.parse::<u64>().ok())
                        .unwrap_or(attempt)
                        .clamp(1, 10)
                }
                Err(
                    TransportError::ConnectionFailed { .. }
                    | TransportError::Timeout { .. }
                    | TransportError::Io(_),
                ) if attempt < 3 => attempt,
                _ => return result,
            };
            // 临时错误最多重读两次，Retry-After 以秒计并限制为十秒。
            sleep(Duration::from_secs(wait)).await;
        }
    }

    async fn read_once(
        &self,
        url: &str,
        headers: HeaderMap,
        limit: Option<u64>,
    ) -> Result<(StatusCode, HeaderMap, Bytes), TransportError> {
        let request = if limit.is_some() {
            self.client.get(url)
        } else {
            self.client.head(url)
        };
        let resp = request
            .headers(headers)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let Some(max_bytes) = limit else {
            return Ok((status, headers, Bytes::new()));
        };
        check_content_length(url, &headers, max_bytes)?;
        let body = resp
            .bytes_stream()
            .map(|result| result.map_err(map_reqwest_error));
        Ok((
            status,
            headers,
            collect_limited(url, max_bytes, body).await?,
        ))
    }

    /// 可选请求体计量文件，只记录请求编号和大小，不记录凭据、地址或内容。
    pub fn with_upload_journal(mut self, path: &Path) -> Result<Self, TransportError> {
        self.journal = Some(UploadJournal::open(path)?);
        Ok(self)
    }

    /// 缓存是可丢弃的性能优化，目录不可用时读取回源，写入失败只记录统计。
    pub fn with_metadata_cache(mut self, path: &Path) -> Self {
        self.metadata_cache = Some(Arc::new(MetadataDiskCache::new(path)));
        self
    }

    fn for_access(write_access: bool) -> Result<Self, TransportError> {
        let mut transport = Self::default();
        if write_access
            && let Some(path) =
                env::var_os("NIXCACHE_UPLOAD_JOURNAL").filter(|path| !path.is_empty())
        {
            transport = transport.with_upload_journal(Path::new(&path))?;
        }
        if let Some(path) =
            env::var_os("NIXCACHE_METADATA_CACHE_DIR").filter(|path| !path.is_empty())
        {
            transport = transport.with_metadata_cache(Path::new(&path));
        }
        Ok(transport)
    }

    fn observe_request(&self, kind: RequestKind) {
        if let Some(cache) = &self.metadata_cache {
            cache.request(kind);
        }
    }

    fn bytes_body(&self, bytes: Bytes) -> Result<Body, TransportError> {
        match &self.journal {
            Some(journal) if !bytes.is_empty() => Ok(Body::wrap_stream(journal.bytes(bytes)?)),
            _ => Ok(Body::from(bytes)),
        }
    }

    fn stream_body(
        &self,
        stream: BoxStream<'static, Result<Bytes, TransportError>>,
    ) -> Result<Body, TransportError> {
        Ok(Body::wrap_stream(match &self.journal {
            Some(journal) => journal.wrap(stream)?,
            None => stream,
        }))
    }

    pub fn client(&self) -> &Client {
        &self.client
    }
}

impl OciTransport for ReqwestTransport {
    type BodyStream = BoxStream<'static, Result<Bytes, TransportError>>;

    async fn cached_metadata(
        &self,
        key: &str,
        digest: &str,
        size: Option<u64>,
        limit: u64,
    ) -> Option<Bytes> {
        match &self.metadata_cache {
            Some(cache) => cache.read(key, digest, size, limit).await,
            None => None,
        }
    }

    async fn cache_metadata(&self, key: &str, digest: &str, bytes: Bytes) {
        if let Some(cache) = &self.metadata_cache {
            cache.write(key, digest, bytes).await;
        }
    }

    fn metadata_cache_stats(&self) -> Option<MetadataCacheStats> {
        self.metadata_cache.as_ref().map(|cache| cache.stats())
    }

    fn metadata_retry(&self, delay: Duration) {
        if let Some(cache) = &self.metadata_cache {
            cache.retry(delay);
        }
    }

    fn retries_get_internally(&self) -> bool {
        // 存储盘点已在 bounded_read 内按请求预算重试，不能再叠加一轮。
        self.budget.is_some()
    }

    async fn head(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError> {
        self.head_with_headers(url, headers).await.map(|(s, _)| s)
    }

    async fn head_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Head);
        let (status, headers, _) = self.bounded_read(url, headers, None).await?;
        Ok((status, headers))
    }

    async fn get(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, HeaderMap, Bytes), TransportError> {
        self.observe_request(RequestKind::Get);
        self.bounded_read(url, headers, Some(max_bytes)).await
    }

    async fn stream(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, HeaderMap, Self::BodyStream), TransportError> {
        self.observe_request(RequestKind::Get);
        let resp = self
            .client
            .get(url)
            .headers(headers)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let status = resp.status();
        let headers = resp.headers().clone();
        check_content_length(url, &headers, max_bytes)?;
        let stream: BoxStream<'static, Result<Bytes, TransportError>> = Box::pin(
            resp.bytes_stream()
                .map(|res| res.map_err(map_reqwest_error)),
        );
        Ok((status, headers, stream))
    }

    async fn post(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Write);
        let resp = self
            .client
            .post(url)
            .headers(headers)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        Ok((resp.status(), resp.headers().clone()))
    }

    async fn post_bytes(
        &self,
        url: &str,
        mut headers: HeaderMap,
        body: Bytes,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Write);
        headers.insert(CONTENT_LENGTH, HeaderValue::from(body.len() as u64));
        if !headers.contains_key(CONTENT_TYPE) {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
        }
        let resp = self
            .client
            .post(url)
            .headers(headers)
            .body(self.bytes_body(body)?)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        Ok((resp.status(), resp.headers().clone()))
    }

    async fn post_stream(
        &self,
        url: &str,
        mut headers: HeaderMap,
        stream: Self::BodyStream,
        content_len: u64,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Write);
        headers.insert(CONTENT_LENGTH, HeaderValue::from(content_len));
        if !headers.contains_key(CONTENT_TYPE) {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
        }
        let body = self.stream_body(stream)?;
        let resp = self
            .client
            .post(url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        Ok((resp.status(), resp.headers().clone()))
    }

    async fn patch_chunk(
        &self,
        url: &str,
        mut headers: HeaderMap,
        chunk: Bytes,
        byte_range: (u64, u64),
    ) -> Result<UploadChunkResponse, TransportError> {
        self.observe_request(RequestKind::Write);
        headers.insert(CONTENT_LENGTH, HeaderValue::from(chunk.len() as u64));
        let range_str = format!("{}-{}", byte_range.0, byte_range.1);
        if let Ok(val) = HeaderValue::from_str(&range_str) {
            headers.insert(CONTENT_RANGE, val);
        }
        if !headers.contains_key(CONTENT_TYPE) {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
        }

        let resp = self
            .client
            .patch(url)
            .headers(headers)
            .body(self.bytes_body(chunk)?)
            .send()
            .await
            .map_err(map_reqwest_error)?;

        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let location = resp_headers
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let range = match resp_headers.get(RANGE) {
            Some(value) => {
                let text = value
                    .to_str()
                    .map_err(|_| TransportError::HeaderParse { header: "Range" })?;
                Some(
                    parse_range_header(text)
                        .ok_or(TransportError::HeaderParse { header: "Range" })?,
                )
            }
            None => None,
        };

        Ok(UploadChunkResponse {
            status,
            headers: resp_headers,
            location,
            range,
        })
    }

    async fn patch_chunk_stream(
        &self,
        url: &str,
        mut headers: HeaderMap,
        stream: Self::BodyStream,
        byte_range: (u64, u64),
    ) -> Result<UploadChunkResponse, TransportError> {
        let chunk_len = byte_range.1.saturating_sub(byte_range.0) + 1;
        headers.insert(CONTENT_LENGTH, HeaderValue::from(chunk_len));
        let range_str = format!("{}-{}", byte_range.0, byte_range.1);
        if let Ok(val) = HeaderValue::from_str(&range_str) {
            headers.insert(CONTENT_RANGE, val);
        }
        if !headers.contains_key(CONTENT_TYPE) {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
        }

        let body = self.stream_body(stream)?;
        let resp = self
            .client
            .patch(url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(map_reqwest_error)?;

        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let location = resp_headers
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let range = match resp_headers.get(RANGE) {
            Some(value) => {
                let text = value
                    .to_str()
                    .map_err(|_| TransportError::HeaderParse { header: "Range" })?;
                Some(
                    parse_range_header(text)
                        .ok_or(TransportError::HeaderParse { header: "Range" })?,
                )
            }
            None => None,
        };

        Ok(UploadChunkResponse {
            status,
            headers: resp_headers,
            location,
            range,
        })
    }

    async fn put_chunk_finish(
        &self,
        url: &str,
        headers: HeaderMap,
        final_chunk: Option<(Bytes, (u64, u64))>,
    ) -> Result<StatusCode, TransportError> {
        self.put_chunk_finish_with_headers(url, headers, final_chunk)
            .await
            .map(|(status, _)| status)
    }

    async fn put_chunk_finish_with_headers(
        &self,
        url: &str,
        mut headers: HeaderMap,
        final_chunk: Option<(Bytes, (u64, u64))>,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Write);
        if let Some((bytes, byte_range)) = final_chunk {
            headers.insert(CONTENT_LENGTH, HeaderValue::from(bytes.len() as u64));
            let range_str = format!("{}-{}", byte_range.0, byte_range.1);
            if let Ok(val) = HeaderValue::from_str(&range_str) {
                headers.insert(CONTENT_RANGE, val);
            }
            if !headers.contains_key(CONTENT_TYPE) {
                headers.insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                );
            }
            let resp = self
                .client
                .put(url)
                .headers(headers)
                .body(self.bytes_body(bytes)?)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            Ok((resp.status(), resp.headers().clone()))
        } else {
            headers.insert(CONTENT_LENGTH, HeaderValue::from(0u64));
            let resp = self
                .client
                .put(url)
                .headers(headers)
                .send()
                .await
                .map_err(map_reqwest_error)?;
            Ok((resp.status(), resp.headers().clone()))
        }
    }

    async fn put_bytes(
        &self,
        url: &str,
        mut headers: HeaderMap,
        body: Bytes,
    ) -> Result<StatusCode, TransportError> {
        self.observe_request(RequestKind::Write);
        headers.insert(CONTENT_LENGTH, HeaderValue::from(body.len() as u64));
        let resp = self
            .client
            .put(url)
            .headers(headers)
            .body(self.bytes_body(body)?)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        Ok(resp.status())
    }

    async fn put_bytes_with_headers(
        &self,
        url: &str,
        mut headers: HeaderMap,
        body: Bytes,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Write);
        headers.insert(CONTENT_LENGTH, HeaderValue::from(body.len() as u64));
        let resp = self
            .client
            .put(url)
            .headers(headers)
            .body(self.bytes_body(body)?)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        Ok((resp.status(), resp.headers().clone()))
    }

    async fn put_stream(
        &self,
        url: &str,
        headers: HeaderMap,
        stream: Self::BodyStream,
        content_len: u64,
    ) -> Result<StatusCode, TransportError> {
        self.put_stream_with_headers(url, headers, stream, content_len)
            .await
            .map(|(status, _)| status)
    }

    async fn put_stream_with_headers(
        &self,
        url: &str,
        mut headers: HeaderMap,
        stream: Self::BodyStream,
        content_len: u64,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Write);
        headers.insert(CONTENT_LENGTH, HeaderValue::from(content_len));
        let body = self.stream_body(stream)?;
        let resp = self
            .client
            .put(url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        Ok((resp.status(), resp.headers().clone()))
    }

    async fn delete(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError> {
        self.observe_request(RequestKind::Delete);
        let resp = self
            .client
            .delete(url)
            .headers(headers)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        Ok(resp.status())
    }

    async fn delete_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Delete);
        let resp = self
            .client
            .delete(url)
            .headers(headers)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        Ok((resp.status(), resp.headers().clone()))
    }

    async fn sleep(&self, duration: Duration) {
        if let Some(cache) = &self.metadata_cache {
            cache.wait(duration);
        }
        sleep(duration).await;
    }
}

/// 自动根据 registry 域名探测驱动并创建 Tokio Reqwest OCI 客户端
pub fn create_tokio_reqwest_client(
    registry: &str,
    repo: &str,
    credentials: impl Into<RegistryCredentials>,
    write_access: bool,
    limits: OciReadLimits,
) -> Result<OciClient<ReqwestTransport>, OciError> {
    let transport = ReqwestTransport::for_access(write_access)?;
    OciClient::with_transport(registry, repo, credentials, write_access, transport, limits)
}

/// 基于指定 Driver 创建 Tokio Reqwest OCI 客户端
pub fn create_tokio_reqwest_client_with_driver(
    registry: &str,
    repo: &str,
    credentials: impl Into<RegistryCredentials>,
    write_access: bool,
    driver: impl Into<OciDriver>,
    limits: OciReadLimits,
) -> Result<OciClient<ReqwestTransport>, OciError> {
    let transport = ReqwestTransport::for_access(write_access)?;
    OciClient::new(
        registry,
        repo,
        credentials,
        write_access,
        driver,
        transport,
        limits,
    )
}

/// 基于指定 RegistryKind 创建 Tokio Reqwest OCI 客户端
pub fn create_tokio_reqwest_client_from_kind(
    kind: RegistryKind,
    registry: &str,
    repo: &str,
    credentials: impl Into<RegistryCredentials>,
    write_access: bool,
    limits: OciReadLimits,
) -> Result<OciClient<ReqwestTransport>, OciError> {
    let transport = ReqwestTransport::for_access(write_access)?;
    OciClient::from_kind(
        kind,
        registry,
        repo,
        credentials,
        write_access,
        transport,
        limits,
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use futures_util::stream::BoxStream;
    use nixcache_oci::{
        BearerChallenge, GenericOciDriver, OciClient, RegistryCredentials, TransportError,
        UploadConfig,
    };
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path, query_param},
    };

    use super::{ReqwestTransport, create_tokio_reqwest_client};

    #[tokio::test]
    async fn inventory_distinguishes_denied_redirect_from_exhausted_budget() {
        use http::HeaderMap;
        use nixcache_oci::OciTransport;
        let server = MockServer::start().await;
        // 用完唯一一次请求。HTTPS 跳转受预算限制，HTTP 跳转仍按原策略拒绝。
        for scheme in ["https", "http"] {
            Mock::given(method("HEAD"))
                .and(path(format!("/{scheme}")))
                .respond_with(
                    ResponseTemplate::new(307)
                        .insert_header("Location", format!("{scheme}://example.invalid/")),
                )
                .mount(&server)
                .await;
            let transport = ReqwestTransport::inventory(1).unwrap();
            let url = format!("{}/{scheme}", server.uri());
            let error = transport.head(&url, HeaderMap::new()).await.unwrap_err();
            if scheme == "https" {
                assert!(
                    matches!(error, TransportError::RequestBudgetExhausted),
                    "{error:?}"
                );
            } else {
                assert!(
                    matches!(error, TransportError::InvalidUri { .. }),
                    "{error:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn inventory_retries_transient_errors_and_shares_the_request_limit() {
        use http::{HeaderMap, StatusCode};
        use nixcache_oci::OciTransport;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        let transport = ReqwestTransport::inventory(3).unwrap();
        assert_eq!(transport.remaining_requests(), Some(3));
        let (status, _, body) = transport
            .get(&server.uri(), HeaderMap::new(), 1024)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "ok");
        assert_eq!(transport.remaining_requests(), Some(1));
        assert_eq!(
            transport
                .head(&server.uri(), HeaderMap::new())
                .await
                .unwrap(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(transport.remaining_requests(), Some(0));
        assert!(
            transport
                .clone()
                .get(&server.uri(), HeaderMap::new(), 1024)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn journal_matches_sent_http_bodies_including_retry() {
        use std::{
            env::temp_dir,
            fs,
            time::{SystemTime, UNIX_EPOCH},
        };

        use http::{HeaderMap, StatusCode};
        use nixcache_oci::OciTransport;

        use super::ReqwestTransport;

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/upload"))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = temp_dir().join(format!("nixcache-journal-{nonce}.jsonl"));
        let transport = ReqwestTransport::default()
            .with_upload_journal(&path)
            .unwrap();
        let url = format!("{}/upload", server.uri());
        let body = Bytes::from(vec![42; 100_000]);
        assert_eq!(
            transport
                .put_bytes(&url, HeaderMap::new(), body.clone())
                .await
                .unwrap(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            transport
                .put_bytes(&url, HeaderMap::new(), body)
                .await
                .unwrap(),
            StatusCode::CREATED
        );
        let requests = server.received_requests().await.unwrap();
        let on_wire: usize = requests.iter().map(|request| request.body.len()).sum();
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let events: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let measured: u64 = events
            .iter()
            .filter_map(|event| event["body_bytes"].as_u64())
            .sum();
        assert_eq!(on_wire, 200_000);
        assert_eq!(measured, on_wire as u64);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["event"] == "begin")
                .count(),
            2
        );
        assert!(!text.contains("/upload"));
    }

    fn stream_for(data: Bytes) -> BoxStream<'static, Result<Bytes, TransportError>> {
        Box::pin(futures_util::stream::iter(vec![Ok(data)]))
    }

    fn chunked_config() -> UploadConfig {
        UploadConfig {
            chunk_threshold_bytes: 1024 * 1024,
            chunk_size_bytes: 1024 * 1024,
            max_retry_attempts: 1,
        }
    }

    #[tokio::test]
    async fn test_bearer_challenge_uses_registry_realm_and_replays_request() {
        let server = MockServer::start().await;
        let host = server.address().to_string();
        let realm = format!("http://{host}/auth/exchange?existing=1");
        let challenge = format!(
            "Bearer realm=\"{realm}\", service=\"{host}\", scope=\"repository:test/repo/nix-cache:pull\""
        );

        Mock::given(method("GET"))
            .and(path("/v2/test/repo/nix-cache/manifests/cache-index"))
            .respond_with(ResponseTemplate::new(401).insert_header("WWW-Authenticate", challenge))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/auth/exchange"))
            .and(query_param("existing", "1"))
            .and(query_param("service", &host))
            .and(query_param("scope", "repository:test/repo/nix-cache:pull"))
            .and(header("Authorization", "Basic Y3VzdG9tOnNlY3JldA=="))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": "realm-token", "expires_in": 120})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/test/repo/nix-cache/manifests/cache-index"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a","size":2},"layers":[]}"#,
            ))
            .mount(&server)
            .await;

        let credentials = nixcache_oci::RegistryCredentials::with_username("custom", "secret");
        let client = super::create_tokio_reqwest_client(
            &host,
            "test/repo",
            credentials,
            false,
            Default::default(),
        )
        .unwrap();
        let artifact = client.manifests().get("cache-index").await.unwrap();
        assert!(artifact.is_some());
    }

    #[tokio::test]
    async fn test_reqwest_transport_token_exchange_mock() {
        let server = MockServer::start().await;
        let host = server.address().to_string();

        Mock::given(method("GET"))
            .and(path("/token"))
            .and(query_param(
                "scope",
                "repository:test/repo/nix-cache:pull,push",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "token": "mocked-jwt-token" })),
            )
            .mount(&server)
            .await;

        let credentials = RegistryCredentials::with_username("custom", "secret-gh-token");
        let client =
            create_tokio_reqwest_client(&host, "test/repo", credentials, true, Default::default())
                .unwrap();
        let challenge = BearerChallenge::new(
            format!("http://{host}/token"),
            Some(host.clone()),
            Some("repository:test/repo/nix-cache:pull,push".to_string()),
        )
        .unwrap();
        let token = client
            .get_token(&challenge)
            .await
            .expect("Failed to fetch token");
        assert_eq!(token.as_ref(), "mocked-jwt-token");

        let cached_token = client
            .get_token(&challenge)
            .await
            .expect("Failed to get cached token");
        assert_eq!(cached_token.as_ref(), "mocked-jwt-token");
    }

    #[tokio::test]
    async fn test_reqwest_streaming_upload_recovers_from_503_and_updates_location() {
        let server = MockServer::start().await;
        let host = server.address().to_string();
        let session = "/v2/test/repo/nix-cache/blobs/uploads/stream-session";
        let relocated_session = "/v2/test/repo/nix-cache/blobs/uploads/relocated-session";

        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/test/repo/nix-cache/blobs/uploads/"))
            .respond_with(ResponseTemplate::new(202).insert_header("Location", session))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path(session))
            .and(header("Content-Range", "0-1048575"))
            .respond_with(ResponseTemplate::new(503).insert_header("Location", relocated_session))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(relocated_session))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path(relocated_session))
            .and(header("Content-Range", "0-1048575"))
            .respond_with(ResponseTemplate::new(202))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(relocated_session))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;

        let transport = super::ReqwestTransport::default();
        let client = OciClient::new(
            &host,
            "test/repo",
            "",
            true,
            GenericOciDriver,
            transport,
            Default::default(),
        )
        .unwrap();
        let result = client
            .blobs()
            .push_resumable(
                stream_for(Bytes::from(vec![0x42; 1024 * 1024])),
                &chunked_config(),
            )
            .await
            .unwrap();

        assert_eq!(result.1, 1024 * 1024);
    }

    #[tokio::test]
    async fn test_reqwest_streaming_upload_recovers_after_patch_timeout() {
        let server = MockServer::start().await;
        let host = server.address().to_string();
        let session = "/v2/test/repo/nix-cache/blobs/uploads/timeout-session";

        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/test/repo/nix-cache/blobs/uploads/"))
            .respond_with(ResponseTemplate::new(202).insert_header("Location", session))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path(session))
            .and(header("Content-Range", "0-1048575"))
            .respond_with(ResponseTemplate::new(202).set_delay(Duration::from_millis(100)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(session))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path(session))
            .and(header("Content-Range", "0-1048575"))
            .respond_with(ResponseTemplate::new(202))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(session))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;

        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(20))
            .build()
            .unwrap();
        let transport = super::ReqwestTransport::new(http_client);
        let client = OciClient::new(
            &host,
            "test/repo",
            "",
            true,
            GenericOciDriver,
            transport,
            Default::default(),
        )
        .unwrap();
        let result = client
            .blobs()
            .push_resumable(
                stream_for(Bytes::from(vec![0x43; 1024 * 1024])),
                &chunked_config(),
            )
            .await
            .unwrap();

        assert_eq!(result.1, 1024 * 1024);
    }
}
