//! Authenticated request primitives shared by all domain clients.

use std::{io::ErrorKind, sync::Arc, time::Duration};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, StatusCode};

use super::{OciClient, ReadOperation, RequestOperation, WriteOperation};
use crate::{
    auth::{BearerChallenge, bearer_header, parse_www_authenticate},
    error::{AuthenticationError, ChallengeError, OciError, TransportError},
    transport::OciTransport,
};

// 沿用 GHCR 元数据和流式读取的两次退避。连接中断和临时 HTTP 错误共享次数上限。
const READ_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_millis(500)];

/// 只传递固定原因，不把连接地址、认证头或响应正文交给诊断观察器。
pub enum ReadFailure {
    Http(u16),
    ConnectionFailed(Option<ErrorKind>),
    Timeout(Option<ErrorKind>),
}

/// 同一次 GET 或 HEAD 内部的读取次数从 1 开始，独立于整条归档的导出次数。
pub struct ReadRetry {
    pub operation: ReadOperation,
    pub attempt: usize,
    pub delay: Duration,
    pub reason: ReadFailure,
}

fn transient_read_failure<B>(
    result: &Result<(StatusCode, HeaderMap, B), TransportError>,
) -> Option<ReadFailure> {
    match result {
        Ok((status, _, _)) if matches!(status.as_u16(), 502..=504 | 522 | 524) => {
            Some(ReadFailure::Http(status.as_u16()))
        }
        Err(error @ TransportError::ConnectionFailed { .. }) => {
            Some(ReadFailure::ConnectionFailed(error.io_kind()))
        }
        Err(error @ TransportError::Timeout { .. }) => Some(ReadFailure::Timeout(error.io_kind())),
        Ok(_)
        | Err(
            TransportError::Io(_)
            | TransportError::RequestBudgetExhausted
            | TransportError::HttpStatus { .. }
            | TransportError::InvalidUri { .. }
            | TransportError::HeaderParse { .. }
            | TransportError::ResponseTooLarge { .. },
        ) => None,
    }
}

impl<T: OciTransport + Clone> OciClient<T> {
    /// 仅当前客户端副本追踪重读，避免并发导出不同路径时混用诊断。
    pub fn observe_read_retries(
        &self,
        observe: impl Fn(ReadRetry) + Send + Sync + 'static,
    ) -> Self {
        let mut client = self.clone();
        client.read_retry = Some(Arc::new(observe));
        client
    }

    async fn retry_read(
        &self,
        operation: ReadOperation,
        attempt: usize,
        delay: Duration,
        reason: ReadFailure,
    ) {
        if let Some(observe) = &self.read_retry {
            observe(ReadRetry {
                operation,
                attempt,
                delay,
                reason,
            });
        }
        self.transport.retry_after(delay).await;
    }

    pub async fn get_token(&self, challenge: &BearerChallenge) -> Result<Arc<str>, OciError> {
        self.token_manager
            .get_token(&self.transport, challenge)
            .await
    }

    pub async fn get_auth_headers(&self) -> Result<HeaderMap, OciError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "Accept",
            HeaderValue::from_static(
                "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json",
            ),
        );
        if let Some(token) = self.token_manager.cached_token().await {
            return Self::request_with_bearer(headers, &token);
        }
        Ok(headers)
    }

    fn request_auth_error(
        operation: impl Into<RequestOperation>,
        status: StatusCode,
        details: AuthenticationError,
    ) -> OciError {
        OciError::AuthenticationFailed {
            operation: operation.into(),
            status,
            details,
        }
    }

    fn request_with_bearer(mut headers: HeaderMap, token: &str) -> Result<HeaderMap, OciError> {
        let value = bearer_header(token).map_err(|source| OciError::AuthChallengeInvalid {
            details: ChallengeError::Bearer(source),
        })?;
        headers.insert("Authorization", value);
        Ok(headers)
    }

    pub async fn request_challenge_for_response(
        &self,
        operation: impl Into<RequestOperation>,
        status: StatusCode,
        headers: &HeaderMap,
    ) -> Result<(BearerChallenge, HeaderMap), OciError> {
        if status != StatusCode::UNAUTHORIZED {
            return Err(Self::request_auth_error(
                operation,
                status,
                AuthenticationError::Status,
            ));
        }
        let challenge = parse_www_authenticate(headers)?.ok_or_else(|| {
            Self::request_auth_error(operation, status, AuthenticationError::Missing)
        })?;
        let token = self
            .token_manager
            .refresh_token(&self.transport, &challenge)
            .await?;
        let request_headers = Self::request_with_bearer(self.get_auth_headers().await?, &token)?;
        Ok((challenge, request_headers))
    }

    // GET 和 HEAD 共用只读重试策略。HEAD 不取正文，仍保留 Content-Length 等响应头。
    async fn request_metadata_with_transient_retry(
        &self,
        url: &str,
        operation: ReadOperation,
        headers: HeaderMap,
        max_bytes: Option<u64>,
    ) -> Result<(StatusCode, HeaderMap, Bytes), OciError> {
        let retries_internally = match max_bytes {
            Some(_) => self.transport.retries_get_internally(),
            None => self.transport.retries_head_internally(),
        };
        let mut delays = READ_RETRY_DELAYS.into_iter().enumerate();
        loop {
            let result = match max_bytes {
                Some(limit) => self.transport.get(url, headers.clone(), limit).await,
                None => self
                    .transport
                    .head_with_headers(url, headers.clone())
                    .await
                    .map(|(status, headers)| (status, headers, Bytes::new())),
            };
            if !retries_internally
                && let Some(reason) = transient_read_failure(&result)
                && let Some((attempt, delay)) = delays.next()
            {
                drop(result);
                self.retry_read(operation, attempt + 1, delay, reason).await;
            } else {
                return Ok(result?);
            }
        }
    }

    async fn request_metadata_with_auth_retry(
        &self,
        url: &str,
        operation: ReadOperation,
        max_bytes: Option<u64>,
    ) -> Result<(StatusCode, HeaderMap, Bytes), OciError> {
        let headers = self.get_auth_headers().await?;
        let first = self
            .request_metadata_with_transient_retry(url, operation, headers, max_bytes)
            .await?;
        if first.0 != StatusCode::UNAUTHORIZED {
            return Ok(first);
        }
        let (_, retry_headers) = self
            .request_challenge_for_response(operation, first.0, &first.1)
            .await?;
        let second = self
            .request_metadata_with_transient_retry(url, operation, retry_headers, max_bytes)
            .await?;
        if second.0 == StatusCode::UNAUTHORIZED {
            return Err(Self::request_auth_error(
                operation,
                second.0,
                AuthenticationError::Rejected,
            ));
        }
        Ok(second)
    }

    pub(super) async fn request_get_with_auth_retry(
        &self,
        url: &str,
        operation: ReadOperation,
        max_bytes: u64,
    ) -> Result<(StatusCode, HeaderMap, Bytes), OciError> {
        self.request_metadata_with_auth_retry(url, operation, Some(max_bytes))
            .await
    }

    pub(super) async fn request_head_with_auth_retry(
        &self,
        url: &str,
        operation: ReadOperation,
    ) -> Result<(StatusCode, HeaderMap), OciError> {
        let (status, headers, _) = self
            .request_metadata_with_auth_retry(url, operation, None)
            .await?;
        Ok((status, headers))
    }

    pub(super) async fn request_post_with_auth_retry(
        &self,
        url: &str,
        operation: WriteOperation,
    ) -> Result<(StatusCode, HeaderMap), OciError> {
        let headers = self.get_auth_headers().await?;
        let first = self.transport.post(url, headers).await?;
        if first.0 != StatusCode::UNAUTHORIZED {
            return Ok(first);
        }
        let (_, retry_headers) = self
            .request_challenge_for_response(operation, first.0, &first.1)
            .await?;
        let second = self.transport.post(url, retry_headers).await?;
        if second.0 == StatusCode::UNAUTHORIZED {
            return Err(Self::request_auth_error(
                operation,
                second.0,
                AuthenticationError::Rejected,
            ));
        }
        Ok(second)
    }

    pub(super) async fn request_put_bytes_with_auth_retry(
        &self,
        url: &str,
        headers: HeaderMap,
        body: Bytes,
        operation: WriteOperation,
    ) -> Result<StatusCode, OciError> {
        let first = self
            .transport
            .put_bytes_with_headers(url, headers.clone(), body.clone())
            .await?;
        if first.0 != StatusCode::UNAUTHORIZED {
            return Ok(first.0);
        }
        let (_, mut retry_headers) = self
            .request_challenge_for_response(operation, first.0, &first.1)
            .await?;
        for (name, value) in &headers {
            if name.as_str() != "authorization" {
                retry_headers.insert(name.clone(), value.clone());
            }
        }
        let second = self
            .transport
            .put_bytes_with_headers(url, retry_headers, body)
            .await?;
        if second.0 == StatusCode::UNAUTHORIZED {
            return Err(Self::request_auth_error(
                operation,
                second.0,
                AuthenticationError::Rejected,
            ));
        }
        Ok(second.0)
    }

    pub(super) async fn request_delete_with_auth_retry(
        &self,
        url: &str,
        operation: WriteOperation,
    ) -> Result<StatusCode, OciError> {
        let headers = self.get_auth_headers().await?;
        let first = self.transport.delete_with_headers(url, headers).await?;
        if first.0 != StatusCode::UNAUTHORIZED {
            return Ok(first.0);
        }
        let (_, retry_headers) = self
            .request_challenge_for_response(operation, first.0, &first.1)
            .await?;
        let second = self
            .transport
            .delete_with_headers(url, retry_headers)
            .await?;
        if second.0 == StatusCode::UNAUTHORIZED {
            return Err(Self::request_auth_error(
                operation,
                second.0,
                AuthenticationError::Rejected,
            ));
        }
        Ok(second.0)
    }

    // 只在向调用方交付首个字节之前恢复临时错误，延迟与元数据读取一致。
    async fn open_stream(
        &self,
        url: &str,
        operation: ReadOperation,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, HeaderMap, T::BodyStream), OciError> {
        let mut delays = READ_RETRY_DELAYS.into_iter().enumerate();
        loop {
            let result = self.transport.stream(url, headers.clone(), max_bytes).await;
            if let Some(reason) = transient_read_failure(&result)
                && let Some((attempt, delay)) = delays.next()
            {
                drop(result);
                self.retry_read(operation, attempt + 1, delay, reason).await;
            } else {
                return Ok(result?);
            }
        }
    }

    pub(super) async fn request_stream_with_auth_retry(
        &self,
        url: &str,
        operation: ReadOperation,
        max_bytes: u64,
        range: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap, T::BodyStream), OciError> {
        let mut headers = self.get_auth_headers().await?;
        headers.extend(range.clone());
        let first = self.open_stream(url, operation, headers, max_bytes).await?;
        if first.0 != StatusCode::UNAUTHORIZED {
            return Ok(first);
        }
        let (_, mut retry_headers) = self
            .request_challenge_for_response(operation, first.0, &first.1)
            .await?;
        retry_headers.extend(range);
        let second = self
            .open_stream(url, operation, retry_headers, max_bytes)
            .await?;
        if second.0 == StatusCode::UNAUTHORIZED {
            return Err(Self::request_auth_error(
                operation,
                second.0,
                AuthenticationError::Rejected,
            ));
        }
        Ok(second)
    }
}
