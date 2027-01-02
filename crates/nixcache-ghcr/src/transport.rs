use crate::error::content_length_error;
use crate::error::oci_error;
use crate::error::transport_error;
use error2::prelude::*;
use nixcache_core::widen;
use std::{
    fmt,
    ops::Deref,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, ready};
use http::{HeaderMap, HeaderValue, StatusCode};
use sha2::{Digest, Sha256};

use crate::{
    error::{OciError, TransportError},
    integrity::{ContentDigest, digest_header, verify_digest, verify_size},
    range::{PartialRange, ResponseSpan},
};

// 签名、查询参数和用户信息不能进入 error2 创建时保存的文本。
fn diagnostic_target(target: &str) -> String {
    if target.contains("://") {
        return "HTTP response".to_owned();
    }
    target
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[track_caller]
pub(crate) fn retry_trace<T>(
    result: &Result<(StatusCode, ResponseHeaders, T), TransportError>,
) -> Box<str> {
    match result {
        Err(error) => error.backtrace().error_message(),
        Ok((status, _, _)) => transport_error::HttpStatus2 { status: *status }
            .build()
            .backtrace()
            .error_message(),
    }
}

/// 声明长度与原始响应头保持同一份只读关联。正文仍须独立计数。
#[must_use]
pub struct ResponseHeaders {
    raw: HeaderMap,
    length: Option<u64>,
}

impl fmt::Debug for ResponseHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseHeaders")
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

impl ResponseHeaders {
    pub fn bounded(url: &str, raw: HeaderMap, max_bytes: u64) -> Result<Self, TransportError> {
        let length = check_content_length(url, &raw, max_bytes).attach()?;
        Ok(Self { raw, length })
    }

    /// `None` 表示没有声明长度，读取时仍会核对字节上限。
    pub fn content_length(&self) -> Option<u64> {
        self.length
    }
}

impl Deref for ResponseHeaders {
    type Target = HeaderMap;

    fn deref(&self) -> &HeaderMap {
        &self.raw
    }
}

#[must_use]
pub struct OciBlobStream<S> {
    headers: ResponseHeaders,
    stream: S,
    span: ResponseSpan,
}

impl<S> fmt::Debug for OciBlobStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OciBlobStream")
            .field("span", &self.span)
            .finish_non_exhaustive()
    }
}

impl<S> OciBlobStream<S> {
    pub fn span(&self) -> ResponseSpan {
        self.span
    }

    pub fn status(&self) -> StatusCode {
        self.span.status()
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn into_stream(self) -> S {
        self.stream
    }

    /// `None` 表示完整响应没有声明正文长度。
    pub fn content_length(&self) -> Option<u64> {
        match self.span {
            ResponseSpan::Full => self.headers.content_length(),
            ResponseSpan::Partial(range) => Some(range.length()),
        }
    }
}

impl<S> OciBlobStream<VerifiedBlobStream<S>> {
    pub(crate) fn open(
        status: StatusCode,
        headers: ResponseHeaders,
        stream: S,
        request: &HeaderMap,
        url: String,
        digest: &ContentDigest,
        limit: u64,
    ) -> Result<Self, OciError> {
        let (span, stream) = match status {
            StatusCode::PARTIAL_CONTENT => {
                let range = PartialRange::from_response(request, &headers).attach()?;
                (
                    ResponseSpan::Partial(range),
                    VerifiedBlobStream::partial(stream, url, range, limit).attach()?,
                )
            }
            StatusCode::OK => (
                ResponseSpan::Full,
                VerifiedBlobStream::new(stream, url, digest, &headers, limit).attach()?,
            ),
            StatusCode::NOT_FOUND => {
                return oci_error::BlobNotFound2 {
                    digest: digest.clone(),
                }
                .fail();
            }
            _ => return oci_error::BlobDownloadFailed2 { status }.fail(),
        };
        Ok(Self {
            headers,
            stream,
            span,
        })
    }
}

/// Content-Length 只能是十进制数字，不能在解析失败后降级为无长度。
pub fn parse_content_length(headers: &HeaderMap) -> Result<Option<u64>, TransportError> {
    use http::header::CONTENT_LENGTH;
    let mut values = headers.get_all(CONTENT_LENGTH).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(content_length_error::Duplicate2
            .build()
            .context(transport_error::ContentLength2));
    }
    let text = value
        .to_str()
        .context(content_length_error::Unreadable2)
        .context(transport_error::ContentLength2)?;
    if text.starts_with('+') {
        return Err(content_length_error::Signed2
            .build()
            .context(transport_error::ContentLength2));
    }
    let length = text
        .parse::<u64>()
        .context(content_length_error::Number2)
        .context(transport_error::ContentLength2)?;
    Ok(Some(length))
}

pub fn check_content_length(
    url: &str,
    headers: &HeaderMap,
    max_bytes: u64,
) -> Result<Option<u64>, TransportError> {
    let length = parse_content_length(headers).attach()?;
    if let Some(length) = length
        && length > max_bytes
    {
        return transport_error::ResponseTooLarge2 {
            url: diagnostic_target(url),
            limit: max_bytes,
            actual: length,
        }
        .fail();
    }
    Ok(length)
}

/// 在 transport 层收集有限 body；检查发生在追加 chunk 之前。
pub async fn collect_limited<S>(
    url: &str,
    max_bytes: u64,
    stream: S,
) -> Result<Bytes, TransportError>
where
    S: Stream<Item = Result<Bytes, TransportError>>,
{
    // 仅按实际收到的块扩容，不将流的 u64 上限当成本机分配长度。
    let mut body = Vec::new();
    let mut stream = std::pin::pin!(stream);
    while let Some(chunk) = stream.as_mut().next().await {
        let chunk = chunk.attach()?;
        let current = widen(body.len());
        let chunk_len = widen(chunk.len());
        let total = current
            .checked_add(chunk_len)
            .context(transport_error::LengthOverflow2 {
                current,
                chunk: chunk_len,
            })?;
        if total > max_bytes {
            return transport_error::ResponseTooLarge2 {
                url: diagnostic_target(url),
                limit: max_bytes,
                actual: total,
            }
            .fail();
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(body))
}

#[derive(Debug, Clone)]
enum StreamHashTerminal {
    Complete(ContentDigest),
    Failed,
    Aborted,
}

#[derive(Debug, Default)]
struct StreamHashInner {
    bytes_streamed: AtomicU64,
    terminal: OnceLock<StreamHashTerminal>,
}

/// 流式哈希的终态快照。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamHashStatus {
    /// 尚未观察到 EOF，也没有发生错误或提前终止。
    InProgress,
    /// 已观察到 EOF，digest 覆盖完整输入。
    Complete,
    /// 底层流返回了错误；该状态不可恢复。
    Failed,
    /// `HashingStream` 在观察到 EOF 前被丢弃。
    Aborted,
}

/// 零锁流式哈希与进度观察句柄。
///
/// `digest` 只在关联的 [`HashingStream`] 观察到底层流的 EOF 后返回完整输入
/// 的 digest。它不会返回已读前缀的 digest；流尚未结束、返回错误或在 EOF 前
/// 被丢弃时均返回 `None`。
#[derive(Clone, Default, Debug)]
pub struct StreamHashState {
    inner: Arc<StreamHashInner>,
}

impl StreamHashState {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn bytes_streamed(&self) -> u64 {
        self.inner.bytes_streamed.load(Ordering::Relaxed)
    }

    #[inline]
    /// `None` 表示尚未产出完整且核实的摘要，终态和传输故障须另查状态。
    pub fn digest(&self) -> Option<ContentDigest> {
        match self.inner.terminal.get() {
            Some(StreamHashTerminal::Complete(digest)) => Some(digest.clone()),
            Some(StreamHashTerminal::Failed | StreamHashTerminal::Aborted) | None => None,
        }
    }

    /// 返回当前终态，但不会暴露不完整输入的 digest。
    #[inline]
    pub fn status(&self) -> StreamHashStatus {
        match self.inner.terminal.get() {
            Some(StreamHashTerminal::Complete(_)) => StreamHashStatus::Complete,
            Some(StreamHashTerminal::Failed) => StreamHashStatus::Failed,
            Some(StreamHashTerminal::Aborted) => StreamHashStatus::Aborted,
            None => StreamHashStatus::InProgress,
        }
    }
}

/// 计算完整输入 SHA-256 的流包装器。
///
/// 只有底层流返回 `None`（EOF）后，关联的 [`StreamHashState::digest`] 才会
/// 变为可用。底层错误会永久进入失败终态；在 EOF 前丢弃此包装器会进入提前
/// 终止终态。这两种情况都不会产生 digest，也不会在后续 poll 中被转化为成功。
#[must_use]
pub struct HashingStream<S> {
    inner: S,
    hasher: Sha256,
    state: StreamHashState,
}

struct WholeDigest {
    expected: ContentDigest,
    header: Option<HeaderValue>,
    hasher: Sha256,
}

/// 部分响应只校验片段长度。完整响应还须在流尾核对摘要。
#[must_use]
pub struct VerifiedBlobStream<S> {
    inner: S,
    target: String,
    whole: Option<WholeDigest>,
    content_length: Option<u64>,
    max_bytes: u64,
    bytes_seen: u64,
    finished: bool,
}

impl<S> VerifiedBlobStream<S> {
    pub(crate) fn partial(
        inner: S,
        target: String,
        range: PartialRange,
        max_bytes: u64,
    ) -> Result<Self, OciError> {
        if range.total() > max_bytes {
            return oci_error::SizeLimitExceeded2 {
                target,
                limit: max_bytes,
                actual: range.total(),
            }
            .fail();
        }
        Ok(Self {
            inner,
            target,
            whole: None,
            content_length: Some(range.length()),
            max_bytes,
            bytes_seen: 0,
            finished: false,
        })
    }

    pub fn new(
        inner: S,
        target: impl Into<String>,
        expected_digest: &ContentDigest,
        headers: &ResponseHeaders,
        max_bytes: u64,
    ) -> Result<Self, OciError> {
        let target = target.into();
        let content_length = headers.content_length();
        if let Some(content_length) = content_length
            && content_length > max_bytes
        {
            return oci_error::SizeLimitExceeded2 {
                target: target.clone(),
                limit: max_bytes,
                actual: content_length,
            }
            .fail();
        }
        Ok(Self {
            inner,
            whole: Some(WholeDigest {
                expected: expected_digest.clone(),
                header: digest_header(&target, headers).attach()?.cloned(),
                hasher: Sha256::new(),
            }),
            target,
            content_length,
            max_bytes,
            bytes_seen: 0,
            finished: false,
        })
    }
}

impl<S> Stream for VerifiedBlobStream<S>
where
    S: Stream<Item = Result<Bytes, TransportError>> + Unpin,
{
    type Item = Result<Bytes, OciError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        match ready!(Pin::new(&mut this.inner).poll_next(cx)) {
            Some(Err(error)) => {
                this.finished = true;
                Poll::Ready(Some(Err(error.context(oci_error::Transport2))))
            }
            Some(Ok(bytes)) => {
                let chunk_len = widen(bytes.len());
                let Some(total) = this.bytes_seen.checked_add(chunk_len) else {
                    this.finished = true;
                    return Poll::Ready(Some(Err(transport_error::LengthOverflow2 {
                        current: this.bytes_seen,
                        chunk: chunk_len,
                    }
                    .build()
                    .context(oci_error::Transport2))));
                };
                if total > this.max_bytes {
                    this.finished = true;
                    return Poll::Ready(Some(
                        oci_error::SizeLimitExceeded2 {
                            target: this.target.clone(),
                            limit: this.max_bytes,
                            actual: total,
                        }
                        .fail(),
                    ));
                }
                this.bytes_seen = total;
                if let Some(whole) = &mut this.whole {
                    whole.hasher.update(&bytes);
                }
                Poll::Ready(Some(Ok(bytes)))
            }
            None => {
                this.finished = true;
                let result = this
                    .content_length
                    .map(|length| verify_size(&this.target, length, this.bytes_seen).attach())
                    .unwrap_or(Ok(()))
                    .attach()
                    .and_then(|_| {
                        let Some(whole) = this.whole.take() else {
                            return Ok(());
                        };
                        let actual = ContentDigest::from_hasher(whole.hasher);
                        verify_digest(
                            &this.target,
                            Some(&whole.expected),
                            whole.header.as_ref(),
                            &actual,
                        )
                        .attach()
                    });
                match result {
                    Ok(()) => Poll::Ready(None),
                    Err(error) => Poll::Ready(Some(Err(error))),
                }
            }
        }
    }
}

impl<S> HashingStream<S> {
    pub fn new(inner: S) -> (Self, StreamHashState) {
        let state = StreamHashState::new();
        (
            Self {
                inner,
                hasher: Sha256::new(),
                state: state.clone(),
            },
            state,
        )
    }

    pub fn state(&self) -> &StreamHashState {
        &self.state
    }
}

impl<S> Drop for HashingStream<S> {
    fn drop(&mut self) {
        self.state
            .inner
            .terminal
            .get_or_init(|| StreamHashTerminal::Aborted);
    }
}

impl<S> Stream for HashingStream<S>
where
    S: Stream<Item = Result<Bytes, TransportError>> + Unpin,
{
    type Item = Result<Bytes, TransportError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if this.state.inner.terminal.get().is_some() {
            return Poll::Ready(None);
        }
        match ready!(Pin::new(&mut this.inner).poll_next(cx)) {
            Some(Ok(bytes)) => {
                // hasher 由当前 stream 独占；共享句柄只观察进度和终态。
                let chunk = widen(bytes.len());
                let current = this.state.bytes_streamed();
                let Some(total) = current.checked_add(chunk) else {
                    this.state
                        .inner
                        .terminal
                        .set(StreamHashTerminal::Failed)
                        .expect("流是终态的唯一写入者");
                    return Poll::Ready(Some(
                        transport_error::LengthOverflow2 { current, chunk }.fail(),
                    ));
                };
                this.hasher.update(&bytes);
                this.state
                    .inner
                    .bytes_streamed
                    .store(total, Ordering::Relaxed);
                Poll::Ready(Some(Ok(bytes)))
            }
            Some(Err(e)) => {
                this.state
                    .inner
                    .terminal
                    .set(StreamHashTerminal::Failed)
                    .expect("流是终态的唯一写入者");
                Poll::Ready(Some(Err(e)))
            }
            None => {
                let digest = ContentDigest::from_hasher(this.hasher.clone());
                this.state
                    .inner
                    .terminal
                    .set(StreamHashTerminal::Complete(digest))
                    .expect("流是终态的唯一写入者");
                Poll::Ready(None)
            }
        }
    }
}

/// 不可变元数据缓存及传输调用计数；只记录数量，不记录地址或凭据。
/// HTTP 库在一次调用中处理的重定向跳数不单独展开。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetadataCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub invalid: u64,
    pub stored: u64,
    pub write_errors: u64,
    pub get_requests: u64,
    pub head_requests: u64,
    pub write_requests: u64,
    pub delete_requests: u64,
    pub retries: u64,
    pub retry_wait_millis: u64,
    pub requested_wait_millis: u64,
}

impl MetadataCacheStats {
    pub fn since(self, earlier: Self) -> Self {
        Self {
            hits: self.hits.saturating_sub(earlier.hits),
            misses: self.misses.saturating_sub(earlier.misses),
            invalid: self.invalid.saturating_sub(earlier.invalid),
            stored: self.stored.saturating_sub(earlier.stored),
            write_errors: self.write_errors.saturating_sub(earlier.write_errors),
            get_requests: self.get_requests.saturating_sub(earlier.get_requests),
            head_requests: self.head_requests.saturating_sub(earlier.head_requests),
            write_requests: self.write_requests.saturating_sub(earlier.write_requests),
            delete_requests: self.delete_requests.saturating_sub(earlier.delete_requests),
            retries: self.retries.saturating_sub(earlier.retries),
            retry_wait_millis: self
                .retry_wait_millis
                .saturating_sub(earlier.retry_wait_millis),
            requested_wait_millis: self
                .requested_wait_millis
                .saturating_sub(earlier.requested_wait_millis),
        }
    }
}

#[expect(
    async_fn_in_trait,
    reason = "传输实现可在本地执行器上运行，不要求返回的 Future 实现 Send"
)]
pub trait OciTransport: 'static {
    type BodyStream: Stream<Item = Result<Bytes, TransportError>> + Unpin + 'static;

    /// 可选的本地不可变元数据读写；调用者仍须校验摘要和描述符，平台默认不缓存。
    /// `None` 表示当前传输没有可复用的副本，调用方须向远端读取。
    async fn cached_metadata(
        &self,
        _key: &str,
        _digest: &ContentDigest,
        _size: Option<u64>,
        _limit: u64,
    ) -> Option<Bytes> {
        None
    }

    async fn cache_metadata(&self, _key: &str, _digest: &ContentDigest, _bytes: Bytes) {}

    /// `None` 表示当前传输未提供元数据缓存统计，调用方应省略该项。
    fn metadata_cache_stats(&self) -> Option<MetadataCacheStats> {
        None
    }

    async fn retry_after(&self, delay: Duration) {
        self.sleep(delay).await;
    }

    /// 已在传输层处理 GET 重试的实现可关闭客户端的额外重试。
    fn retries_get_internally(&self) -> bool {
        false
    }

    /// HEAD 可能使用独立的传输实现，按实际重试行为单独声明。
    fn retries_head_internally(&self) -> bool {
        false
    }

    async fn head(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError>;

    async fn head_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, ResponseHeaders), TransportError>;

    async fn get(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, ResponseHeaders, Bytes), TransportError>;

    async fn stream(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: u64,
    ) -> Result<(StatusCode, ResponseHeaders, Self::BodyStream), TransportError>;

    async fn post(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError>;

    async fn put_bytes(
        &self,
        url: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<StatusCode, TransportError>;

    /// 与 `put_bytes` 相同，但保留 response headers 以便处理 Bearer challenge。
    async fn put_bytes_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.put_bytes(url, headers, body)
            .await
            .attach()
            .map(|status| (status, HeaderMap::new()))
    }

    async fn delete(&self, url: &str, headers: HeaderMap) -> Result<StatusCode, TransportError>;

    /// 与 `delete` 相同，但保留 response headers 以便处理 Bearer challenge。
    async fn delete_with_headers(
        &self,
        url: &str,
        headers: HeaderMap,
    ) -> Result<(StatusCode, HeaderMap), TransportError> {
        self.delete(url, headers)
            .await
            .attach()
            .map(|status| (status, HeaderMap::new()))
    }

    async fn sleep(&self, duration: Duration);
}

#[cfg(test)]
mod tests {
    use crate::error::ContentLengthError;
    use bytes::Bytes;
    use futures_util::{StreamExt, stream};
    use http::{HeaderMap, HeaderValue};

    use super::{
        HashingStream, ResponseHeaders, StreamHashStatus, VerifiedBlobStream, check_content_length,
        collect_limited, parse_content_length,
    };
    use crate::{ContentDigest, OciError, TransportError};
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn maximum_length_cannot_hide_an_extra_chunk() {
        let input = || stream::iter([Ok::<_, TransportError>(Bytes::from_static(b"x"))]);
        let mut download = VerifiedBlobStream::new(
            input(),
            "blob",
            &ContentDigest::from_bytes(b"x"),
            &ResponseHeaders::bounded("blob", HeaderMap::new(), u64::MAX).unwrap(),
            u64::MAX,
        )
        .unwrap();
        download.bytes_seen = u64::MAX;
        assert!(matches!(
            download.next().await,
            Some(Err(OciError::Transport {
                source: TransportError::LengthOverflow {
                    current: u64::MAX,
                    chunk: 1,
                    ..
                },
                ..
            }))
        ));
        assert!(download.next().await.is_none());

        let (mut upload, state) = HashingStream::new(input());
        state
            .inner
            .bytes_streamed
            .store(u64::MAX, Ordering::Relaxed);
        assert!(matches!(
            upload.next().await,
            Some(Err(TransportError::LengthOverflow {
                current: u64::MAX,
                chunk: 1,
                ..
            }))
        ));
        assert_eq!(state.status(), StreamHashStatus::Failed);
        assert_eq!(state.bytes_streamed(), u64::MAX);
        assert!(upload.next().await.is_none());
        assert!(state.digest().is_none());
    }

    #[tokio::test]
    async fn collect_limited_rejects_chunked_body_before_append() {
        let chunks = stream::iter(vec![
            Ok(Bytes::from_static(b"123")),
            Ok(Bytes::from_static(b"45")),
        ]);
        let error = collect_limited("blob", 4, chunks)
            .await
            .expect_err("the second chunk must exceed the limit");
        assert!(matches!(
            error,
            TransportError::ResponseTooLarge {
                limit: 4,
                actual: 5,
                ..
            }
        ));
    }

    #[test]
    fn signed_target_is_removed_before_error_construction() {
        use error2::Error2;
        let mut headers = HeaderMap::new();
        headers.insert("Content-Length", HeaderValue::from_static("9"));
        let err = check_content_length(
            "https://synthetic:secret@example.org/object?signature=private",
            &headers,
            8,
        )
        .unwrap_err();
        let trace = err.backtrace().error_message();
        assert!(!trace.contains("secret"));
        assert!(!trace.contains("private"));
        assert!(trace.contains("observed 9"));
    }

    #[test]
    fn content_length_is_parsed_and_checked_before_body_reads() {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Length", HeaderValue::from_static("9"));
        assert_eq!(parse_content_length(&headers).unwrap(), Some(9));
        assert!(matches!(
            check_content_length("blob", &headers, 8),
            Err(TransportError::ResponseTooLarge {
                limit: 8,
                actual: 9,
                ..
            })
        ));

        headers.insert("Content-Length", HeaderValue::from_static("invalid"));
        assert!(matches!(
            parse_content_length(&headers),
            Err(TransportError::ContentLength {
                source: ContentLengthError::Number { .. },
                ..
            })
        ));
        headers.insert("Content-Length", HeaderValue::from_bytes(&[0xff]).unwrap());
        assert!(matches!(
            parse_content_length(&headers),
            Err(TransportError::ContentLength {
                source: ContentLengthError::Unreadable { .. },
                ..
            })
        ));
        headers.insert("Content-Length", HeaderValue::from_static("+7"));
        assert!(matches!(
            parse_content_length(&headers),
            Err(TransportError::ContentLength {
                source: ContentLengthError::Signed { .. },
                ..
            })
        ));
        headers.append("Content-Length", HeaderValue::from_static("7"));
        assert!(matches!(
            parse_content_length(&headers),
            Err(TransportError::ContentLength {
                source: ContentLengthError::Duplicate { .. },
                ..
            })
        ));
    }

    #[tokio::test]
    async fn verified_stream_only_finishes_successfully_after_eof_digest_check() {
        let body = Bytes::from_static(b"stream body");
        let digest = ContentDigest::from_bytes(&body);
        let mut headers = HeaderMap::new();
        headers.insert(
            "Content-Length",
            HeaderValue::from_str(&body.len().to_string()).unwrap(),
        );
        headers.insert(
            "Docker-Content-Digest",
            HeaderValue::from_str(digest.as_str()).unwrap(),
        );
        let mut verified = VerifiedBlobStream::new(
            stream::iter(vec![Ok::<Bytes, TransportError>(body.clone())]),
            "blob",
            &digest,
            &ResponseHeaders::bounded("blob", headers, 1024).unwrap(),
            1024,
        )
        .unwrap();
        assert_eq!(verified.next().await.unwrap().unwrap(), body);
        assert!(verified.next().await.is_none());

        let wrong_digest =
            "sha256:0000000000000000000000000000000000000000000000000000000000000000";
        let mut wrong = VerifiedBlobStream::new(
            stream::iter(vec![Ok::<Bytes, TransportError>(Bytes::from_static(
                b"stream body",
            ))]),
            "blob",
            &ContentDigest::parse(wrong_digest).unwrap(),
            &ResponseHeaders::bounded("blob", HeaderMap::new(), 1024).unwrap(),
            1024,
        )
        .unwrap();
        assert!(wrong.next().await.unwrap().is_ok());
        assert!(matches!(
            wrong.next().await,
            Some(Err(OciError::DigestMismatch { .. }))
        ));
    }

    #[tokio::test]
    async fn verified_stream_rejects_size_mismatch_and_cumulative_overflow() {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Length", HeaderValue::from_static("10"));
        let digest = ContentDigest::from_bytes(b"12345");
        let mut short = VerifiedBlobStream::new(
            stream::iter(vec![Ok::<Bytes, TransportError>(Bytes::from_static(
                b"12345",
            ))]),
            "blob",
            &digest,
            &ResponseHeaders::bounded("blob", headers, 100).unwrap(),
            100,
        )
        .unwrap();
        assert!(short.next().await.unwrap().is_ok());
        assert!(matches!(
            short.next().await,
            Some(Err(OciError::SizeMismatch { .. }))
        ));

        let digest = ContentDigest::from_bytes(b"1234");
        let mut oversized = VerifiedBlobStream::new(
            stream::iter(vec![Ok::<Bytes, TransportError>(Bytes::from_static(
                b"1234",
            ))]),
            "blob",
            &digest,
            &ResponseHeaders::bounded("blob", HeaderMap::new(), 3).unwrap(),
            3,
        )
        .unwrap();
        assert!(matches!(
            oversized.next().await,
            Some(Err(OciError::SizeLimitExceeded { .. }))
        ));
    }
}
