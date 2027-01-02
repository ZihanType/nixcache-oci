use crate::error::transport_error;
use error2::prelude::*;
use nixcache_core::Repository;
use nixcache_core::widen;
use nixcache_core::{diagnostic, private_diagnostic, public_warning};
use std::{
    error::Error,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{
    StreamExt,
    stream::{BoxStream, once},
};
use http::{HeaderMap, HeaderValue, StatusCode, header::CONTENT_LENGTH};
use reqwest::{Body, Client, redirect::Policy};

use crate::{
    ContentDigest, GhcrConfig, MetadataCacheStats, OciClient, OciError, OciTransport,
    RegistryCredentials, TransportError, collect_limited,
    metadata_cache::{MetadataDiskCache, RequestKind},
    operations::Operations,
    transport::{ResponseHeaders, retry_trace},
    upload_journal::UploadJournal,
};

#[track_caller]
fn map_reqwest_error(err: reqwest::Error) -> TransportError {
    // 重定向地址可能带签名。去掉地址后保留可按类型检查的请求错误。
    let source = err.without_url();
    if source.is_timeout() {
        source.context(transport_error::Timeout2)
    } else if let Some(status) = source.status() {
        source.context(transport_error::RequestStatus2 { status })
    } else if matches!(
        source
            .source()
            .and_then(|e| e.downcast_ref::<TransportError>()),
        Some(TransportError::RequestBudgetExhausted { .. })
    ) {
        transport_error::RequestBudgetExhausted2.build()
    } else if source.is_builder() || source.is_redirect() {
        source.context(transport_error::InvalidUri2)
    } else {
        source.context(transport_error::ConnectionFailed2)
    }
}

/// 同一路径的尝试共享发送记录。只记 HTTP 客户端取走完整正文，成功与否另由归档核验裁定。
#[derive(Clone, Debug, Default)]
pub struct BlobTransfer(Arc<AtomicBool>);

impl BlobTransfer {
    pub fn sent(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug)]
pub struct ReqwestTransport {
    client: Client,
    journal: Option<UploadJournal>,
    operations: Operations,
    pub(crate) transfer: Option<BlobTransfer>,
    budget: Option<Arc<AtomicUsize>>,
    metadata_cache: Option<Arc<MetadataDiskCache>>,
}

fn reserve(budget: &AtomicUsize) -> bool {
    budget
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self::new(client)
    }
}

impl ReqwestTransport {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            journal: None,
            operations: Operations::default(),
            budget: None,
            metadata_cache: None,
            transfer: None,
        }
    }

    /// 统计任务可按剩余额度缩小下一批请求，实际扣减仍由传输层原子执行。
    /// `None` 表示未配置请求上限，当前传输无需报告剩余额度。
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
                    attempt.error(transport_error::RequestBudgetExhausted2.build())
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .map_err(|error| map_reqwest_error(error))?;
        let mut transport = Self::new(client);
        transport.budget = Some(budget);
        Ok(transport)
    }

    async fn bounded_read(
        &self,
        url: &str,
        headers: HeaderMap,
        limit: Option<u64>,
    ) -> Result<(StatusCode, ResponseHeaders, Bytes), TransportError> {
        let mut attempt = 0u64;
        loop {
            if let Some(budget) = &self.budget
                && !reserve(budget)
            {
                return transport_error::RequestBudgetExhausted2.fail();
            }
            attempt = attempt.saturating_add(1);
            let result = self.read_once(url, headers.clone(), limit).await.attach();
            if self.budget.is_none() {
                return result;
            }
            let wait = match &result {
                Ok((status, h, _)) if matches!(status.as_u16(), 429 | 502..=504 | 522 | 524) => {
                    if attempt == 3 {
                        return Err(transport_error::HttpStatus2 { status: *status }.build());
                    }
                    if let Some(header) = h.get("retry-after")
                        && let Ok(value) = header.to_str()
                        && let Ok(seconds) = value.parse::<u64>()
                    {
                        seconds.clamp(1, 10)
                    } else {
                        // 不支持的日期格式和非法提示均回退到本次退避，原重试原因仍由下方记录。
                        attempt
                    }
                }
                Err(
                    TransportError::ConnectionFailed { .. }
                    | TransportError::Timeout { .. }
                    | TransportError::Io { .. },
                ) if attempt < 3 => attempt,
                _ => return result,
            };
            // 临时错误最多重读两次，Retry-After 以秒计并限制为十秒。
            let trace = retry_trace(&result);
            diagnostic!("盘点请求第 {attempt} 次失败，等待 {wait} 秒后重试\n{trace}");
            self.retry_after(Duration::from_secs(wait)).await;
        }
    }

    async fn read_once(
        &self,
        url: &str,
        headers: HeaderMap,
        limit: Option<u64>,
    ) -> Result<(StatusCode, ResponseHeaders, Bytes), TransportError> {
        let request = if limit.is_some() {
            self.client.get(url)
        } else {
            self.client.head(url)
        };
        let resp = self
            .operations
            .registry(request.headers(headers))
            .await
            .map_err(|error| map_reqwest_error(error))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let Some(max_bytes) = limit else {
            return Ok((
                status,
                ResponseHeaders::bounded(url, headers, u64::MAX).attach()?,
                Bytes::new(),
            ));
        };
        let headers = ResponseHeaders::bounded(url, headers, max_bytes).attach()?;
        let body = resp
            .bytes_stream()
            .map(|result| result.map_err(|error| map_reqwest_error(error)));
        Ok((
            status,
            headers,
            collect_limited(url, max_bytes, body).await.attach()?,
        ))
    }

    /// 目录不可用时读取回源，读写故障保留计数与私有诊断。
    pub fn with_metadata_cache(mut self, path: &Path) -> Self {
        self.metadata_cache = Some(Arc::new(MetadataDiskCache::new(path)));
        self
    }

    pub(super) fn configure(&mut self, config: &GhcrConfig, write_access: bool) {
        // 计量不可用时仍发送原请求，汇总端独立核对预期来源。
        self.journal = config
            .upload_journal
            .as_deref()
            .filter(|_| write_access)
            .and_then(
                |path| match UploadJournal::open(path, config.private_metrics).attach() {
                    Ok(journal) => Some(journal),
                    Err(error) => {
                        private_diagnostic!(
                            "无法创建上传计量日志\n{}",
                            error.backtrace().error_message()
                        );
                        public_warning!("警告：无法创建上传计量日志");
                        None
                    }
                },
            );
        self.operations = config
            .operations
            .as_deref()
            .map(Operations::open)
            .unwrap_or_default();
        self.metadata_cache = config
            .metadata_cache_dir
            .as_deref()
            .map(|path| Arc::new(MetadataDiskCache::new(path)));
    }

    fn observe_request(&self, kind: RequestKind) {
        if let Some(cache) = &self.metadata_cache {
            cache.request(kind);
        }
    }

    fn bytes_body(&self, bytes: Bytes) -> Body {
        let mut remaining = bytes.len();
        let stream = match &self.journal {
            Some(journal) if !bytes.is_empty() => journal.bytes(bytes),
            _ if self.transfer.is_some() => once(async move { Ok(bytes) }).boxed(),
            _ => return Body::from(bytes),
        };
        let Some(transfer) = self.transfer.clone() else {
            return Body::wrap_stream(stream);
        };
        Body::wrap_stream(stream.map(move |chunk| {
            let chunk = chunk.attach()?;
            remaining =
                remaining
                    .checked_sub(chunk.len())
                    .context(transport_error::LengthOverflow2 {
                        current: widen(remaining),
                        chunk: widen(chunk.len()),
                    })?;
            if remaining == 0 {
                transfer.0.store(true, Ordering::Relaxed);
            }
            Ok::<_, TransportError>(chunk)
        }))
    }

    pub fn client(&self) -> &Client {
        &self.client
    }
}

impl OciTransport for ReqwestTransport {
    type BodyStream = BoxStream<'static, Result<Bytes, TransportError>>;

    /// `None` 表示没有启用缓存或没有可用的副本，仍可向注册表请求原文。
    async fn cached_metadata(
        &self,
        key: &str,
        digest: &ContentDigest,
        size: Option<u64>,
        limit: u64,
    ) -> Option<Bytes> {
        match &self.metadata_cache {
            Some(cache) => cache.read(key, digest, size, limit).await,
            None => None,
        }
    }

    async fn cache_metadata(&self, key: &str, digest: &ContentDigest, bytes: Bytes) {
        if let Some(cache) = &self.metadata_cache {
            cache.write(key, digest, bytes).await;
        }
    }

    /// `None` 表示未开启元数据缓存，无需报告命中与写入计数。
    fn metadata_cache_stats(&self) -> Option<MetadataCacheStats> {
        self.metadata_cache.as_ref().map(|cache| cache.stats())
    }

    async fn retry_after(&self, delay: Duration) {
        if let Some(cache) = &self.metadata_cache
            && let Err(error) = cache.retry(delay)
        {
            diagnostic!("退避毫秒数越界，本次等待计量缺失\n{error}");
        }
        self.operations.pause(delay, true).await;
    }

    fn retries_get_internally(&self) -> bool {
        // 存储盘点已在 bounded_read 内按请求预算重试，不能再叠加一轮。
        self.budget.is_some()
    }

    fn retries_head_internally(&self) -> bool {
        self.budget.is_some()
    }

    async fn head(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError> {
        self.head_with_headers(url, headers)
            .await
            .attach()
            .map(|(s, _)| s)
    }

    async fn head_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, ResponseHeaders), TransportError> {
        self.observe_request(RequestKind::Head);
        let (status, headers, _) = self.bounded_read(url, headers, None).await.attach()?;
        Ok((status, headers))
    }

    async fn get(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, ResponseHeaders, Bytes), TransportError> {
        self.observe_request(RequestKind::Get);
        self.bounded_read(url, headers, Some(max_bytes))
            .await
            .attach()
    }

    async fn stream(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, ResponseHeaders, Self::BodyStream), TransportError> {
        self.observe_request(RequestKind::Get);
        let resp = self
            .operations
            .registry(self.client.get(url).headers(headers))
            .await
            .map_err(|error| map_reqwest_error(error))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let headers = ResponseHeaders::bounded(url, headers, max_bytes).attach()?;
        let stream: BoxStream<'static, Result<Bytes, TransportError>> = Box::pin(
            resp.bytes_stream()
                .map(|res| res.map_err(|error| map_reqwest_error(error))),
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
            .operations
            .registry(self.client.post(url).headers(headers))
            .await
            .map_err(|error| map_reqwest_error(error))?;
        Ok((resp.status(), resp.headers().clone()))
    }

    async fn put_bytes(
        &self,
        url: &str,
        mut headers: HeaderMap,
        body: Bytes,
    ) -> Result<StatusCode, TransportError> {
        self.observe_request(RequestKind::Write);
        headers.insert(CONTENT_LENGTH, HeaderValue::from(widen(body.len())));
        let resp = self
            .operations
            .registry(
                self.client
                    .put(url)
                    .headers(headers)
                    .body(self.bytes_body(body)),
            )
            .await
            .map_err(|error| map_reqwest_error(error))?;
        Ok(resp.status())
    }

    async fn put_bytes_with_headers(
        &self,
        url: &str,
        mut headers: HeaderMap,
        body: Bytes,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Write);
        headers.insert(CONTENT_LENGTH, HeaderValue::from(widen(body.len())));
        let resp = self
            .operations
            .registry(
                self.client
                    .put(url)
                    .headers(headers)
                    .body(self.bytes_body(body)),
            )
            .await
            .map_err(|error| map_reqwest_error(error))?;
        Ok((resp.status(), resp.headers().clone()))
    }

    async fn delete(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError> {
        self.observe_request(RequestKind::Delete);
        let resp = self
            .operations
            .registry(self.client.delete(url).headers(headers))
            .await
            .map_err(|error| map_reqwest_error(error))?;
        Ok(resp.status())
    }

    async fn delete_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.observe_request(RequestKind::Delete);
        let resp = self
            .operations
            .registry(self.client.delete(url).headers(headers))
            .await
            .map_err(|error| map_reqwest_error(error))?;
        Ok((resp.status(), resp.headers().clone()))
    }

    async fn sleep(&self, duration: Duration) {
        if let Some(cache) = &self.metadata_cache
            && let Err(error) = cache.wait(duration)
        {
            diagnostic!("等待毫秒数越界，本次等待计量缺失\n{error}");
        }
        self.operations.pause(duration, false).await;
    }
}

/// 创建用于 GHCR 的 Tokio Reqwest 客户端。
pub fn reader(
    registry: &str,
    repo: &Repository,
    credentials: RegistryCredentials,
    config: GhcrConfig,
) -> Result<OciClient<ReqwestTransport>, OciError> {
    OciClient::read_with_reqwest(
        registry,
        repo,
        credentials,
        ReqwestTransport::default(),
        config,
    )
    .attach()
}

pub(crate) fn create_tokio_reqwest_client(
    registry: &str,
    repo: &Repository,
    credentials: RegistryCredentials,
    write_access: bool,
    config: GhcrConfig,
) -> Result<OciClient<ReqwestTransport>, OciError> {
    OciClient::with_reqwest_transport(
        registry,
        repo,
        credentials,
        write_access,
        ReqwestTransport::default(),
        config,
    )
    .attach()
}

#[cfg(test)]
mod tests {
    use nixcache_core::widen;
    use std::fs;

    use crate::upload_journal::UploadEvent;
    use bytes::Bytes;
    use http::{HeaderMap, StatusCode};
    use nixcache_core::json::from_str;
    use tempfile::tempdir;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path, query_param},
    };

    use super::{ReqwestTransport, create_tokio_reqwest_client};
    use crate::{BearerChallenge, GhcrConfig, OciTransport, RegistryCredentials, TransportError};

    #[tokio::test]
    async fn connection_diagnostics_only_report_real_io_kinds() {
        use super::transport_error;
        use error2::prelude::*;
        use futures_util::stream;
        use reqwest::{Body, Response};
        use std::io::{self, ErrorKind};

        let stream = stream::iter([Err::<Bytes, _>(io::Error::from(ErrorKind::ConnectionReset))]);
        let response = Response::from(http::Response::new(Body::wrap_stream(stream)));
        let error = super::map_reqwest_error(response.bytes().await.unwrap_err());
        assert_eq!(error.io_kind(), Some(ErrorKind::ConnectionReset));
        assert!(
            matches!(error, TransportError::ConnectionFailed { source, .. } if source.is_decode())
        );
        assert_eq!(
            transport_error::RequestBudgetExhausted2.build().io_kind(),
            None
        );
    }

    #[tokio::test]
    async fn request_timeout_preserves_source_without_signed_url() {
        use error2::Error2;
        use reqwest::Client;
        use std::time::Duration;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let error = Client::new()
            .get(format!("{}/?signature=private", server.uri()))
            .timeout(Duration::from_millis(50))
            .send()
            .await
            .unwrap_err();
        let error = super::map_reqwest_error(error);
        assert!(
            matches!(&error, TransportError::Timeout { source, .. } if source.is_timeout() && source.url().is_none())
        );
        assert!(!format!("{error:?}").contains("signature=private"));
        assert!(
            !error
                .backtrace()
                .error_message()
                .contains("signature=private")
        );
    }

    #[tokio::test]
    async fn inventory_distinguishes_denied_redirect_from_exhausted_budget() {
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
                    matches!(error, TransportError::RequestBudgetExhausted { .. }),
                    "{error:?}"
                );
            } else {
                assert!(
                    matches!(&error, TransportError::InvalidUri { source, .. } if source.is_redirect() && source.url().is_none()),
                    "{error:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn inventory_retries_transient_errors_and_shares_the_request_limit() {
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
        let dir = tempdir().unwrap();
        let path = dir.path().join("uploads.jsonl");
        let config = GhcrConfig {
            upload_journal: Some(path.clone()),
            ..Default::default()
        };
        let client = create_tokio_reqwest_client(
            &server.address().to_string(),
            &"test/repo".parse().unwrap(),
            RegistryCredentials::anonymous(),
            true,
            config,
        )
        .unwrap();
        let transport = client.transport();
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
        let on_wire: usize = requests
            .iter()
            .map(|request| request.body.len())
            .try_fold(0usize, usize::checked_add)
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let events: Vec<UploadEvent> = text.lines().map(|line| from_str(line).unwrap()).collect();
        let measured: u64 = events
            .iter()
            .filter_map(|event| match event {
                UploadEvent::End { body_bytes, .. } => Some(body_bytes),
                UploadEvent::Journal { .. } | UploadEvent::Begin { .. } => None,
            })
            .copied()
            .try_fold(0u64, u64::checked_add)
            .unwrap();
        assert_eq!(on_wire, 200_000);
        assert_eq!(measured, widen(on_wire));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, UploadEvent::Begin { .. }))
                .count(),
            2
        );
        assert!(!text.contains("/upload"));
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
            .and(path("/v2/test/repo/nix-cache/manifests/fixture-manifest"))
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
                    .set_body_string(r#"{"access_token":"realm-token","expires_in":120}"#),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/test/repo/nix-cache/manifests/fixture-manifest"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a","size":2},"layers":[]}"#,
            ))
            .mount(&server)
            .await;

        let credentials = RegistryCredentials::with_username("custom", "secret").unwrap();
        let client = create_tokio_reqwest_client(
            &host,
            &"test/repo".parse().unwrap(),
            credentials,
            false,
            Default::default(),
        )
        .unwrap();
        use crate::OciTag;
        let artifact = client
            .manifests()
            .fetch_artifact(&"fixture-manifest".parse::<OciTag>().unwrap())
            .await
            .unwrap();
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
                ResponseTemplate::new(200).set_body_string(r#"{"token":"mocked-jwt-token"}"#),
            )
            .mount(&server)
            .await;

        let credentials = RegistryCredentials::with_username("custom", "secret-gh-token").unwrap();
        let client = create_tokio_reqwest_client(
            &host,
            &"test/repo".parse().unwrap(),
            credentials,
            true,
            Default::default(),
        )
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
        assert_eq!(token.authorization(), "Bearer mocked-jwt-token");

        let cached_token = client
            .get_token(&challenge)
            .await
            .expect("Failed to get cached token");
        assert_eq!(cached_token.authorization(), "Bearer mocked-jwt-token");
    }
}
