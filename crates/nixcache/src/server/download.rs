//! 大归档按范围重试并顺序交付。每个待交付分段都占一个全局名额。
use crate::server::error::download_error;
use crate::server::error::proxy_index_error;
use crate::server::error::{part_error, partial_error};
use error2::prelude::*;
use std::{
    collections::BTreeMap,
    fmt,
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::http::{HeaderMap, StatusCode, header::RANGE};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use nixcache_core::{
    NarDigest, diagnostic, local_notice, lookup::NarRequest, private_diagnostic, runtime_debug,
    signature::nix32, widen,
};
use nixcache_ghcr::{
    ContentDigest, OciClient, OciError, ReqwestTransport,
    range::{ResponseSpan, validate_partial},
};
use reqwest::Client;
use ring::digest::{Context, SHA256};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::spawn_blocking,
    time::{sleep, timeout},
};

use super::{
    error::{DownloadError, PartError, ProxyIndexError},
    index::CacheIndex,
    partial::{Archive, Store},
};

// 个人设备的下载窗口。压缩后至少 8 MiB，单文件最多 8 个 2 MiB 分段，进程合计 16 个。
pub(super) const THRESHOLD: u64 = 8 << 20;
const PART: u64 = 2 << 20;
const WINDOW: usize = 8;
const GLOBAL: usize = 16;
// 故障最多再试五次，沿用注册表读取的超时，先等 250 ms 再逐次翻倍。
const RETRIES: u32 = 5;
const TIMEOUT: Duration = Duration::from_secs(120);

/// 私有索引和上游 URL 使用不同摘要编码。比较和残片目录统一使用规范的 Nix base32。
#[derive(Clone, Debug, Eq, PartialEq)]
#[must_use]
pub(super) struct ArchiveHash(String);
impl ArchiveHash {
    /// `None` 表示文本无法识别为受支持的摘要，调用方按请求类型处理。
    pub(super) fn parse(text: &str) -> Option<Self> {
        nix32(text).map(Self)
    }
    /// `None` 表示不符合规范的摘要目录名，扫描时不应将其计入缓存。
    pub(super) fn from_directory(text: &str) -> Option<Self> {
        Self::parse(&format!("sha256:{text}")).filter(|hash| hash.0 == text)
    }
}
impl fmt::Display for ArchiveHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 只在注册表已返回 BlobNotFound 时构造，保留来源供诊断。

#[derive(Debug)]
pub(super) struct LengthMismatch {
    expected: u64,
    actual: u64,
}
impl std::fmt::Display for LengthMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            expected, actual, ..
        } = self;
        write!(f, "预期 {expected} 字节，收到 {actual} 字节")
    }
}

impl LengthMismatch {
    /// `None` 表示实测长度符合预期，无需构造长度冲突。
    fn between(expected: u64, actual: u64) -> Option<Self> {
        (expected != actual).then_some(Self { expected, actual })
    }
    pub(super) fn is_short(&self) -> bool {
        self.actual < self.expected
    }
}

#[derive(Clone)]
pub(super) struct Downloads {
    slots: Arc<Semaphore>,
    store: Option<Store>,
}

#[derive(Clone)]
pub(super) enum Source {
    Private {
        client: Arc<OciClient<ReqwestTransport>>,
        digest: NarDigest,
        index: CacheIndex,
        name: NarRequest,
    },
    Official(Client, String),
}

type DownloadStream = stream::BoxStream<'static, Result<Bytes, DownloadError>>;

enum Payload {
    Range(Bytes),
    Full(stream::BoxStream<'static, Result<Bytes, PartError>>),
}

type Piece = (Payload, OwnedSemaphorePermit);

/// 尚未发送响应头时，重试和 HTTP 响应使用同一套分类。重试耗尽后返回 502。
#[derive(Debug)]
pub(super) enum Disposition {
    Retry(ProxyIndexError),
    NotFound,
    Integrity,
    Unavailable,
}

impl PartError {
    fn disposition(&self) -> Disposition {
        match self {
            Self::Overflow { .. } | Self::Capacity { .. } => Disposition::Integrity,
            Self::Removed { .. } => Disposition::NotFound,
            Self::ConfirmMissing { reason, .. } => match reason {
                ProxyIndexError::Integrity { .. } | ProxyIndexError::Narinfo { .. } => {
                    Disposition::Integrity
                }
                ProxyIndexError::Isolated { .. }
                | ProxyIndexError::Remote { .. }
                | ProxyIndexError::Unavailable { .. }
                | ProxyIndexError::Archive { .. } => Disposition::Unavailable,
            },
            Self::PrivateRequest { source: error, .. } => match ProxyIndexError::from_read(error) {
                ProxyIndexError::Integrity { .. } | ProxyIndexError::Narinfo { .. } => {
                    Disposition::Integrity
                }
                ProxyIndexError::Isolated { .. }
                | ProxyIndexError::Remote { .. }
                | ProxyIndexError::Unavailable { .. }
                | ProxyIndexError::Archive { .. } => {
                    Disposition::Retry(proxy_index_error::Unavailable2.build())
                }
            },
            // 正文出错仍允许重读，若交付中最终失败，健康状态取决于实际的 OCI 错误。
            Self::PrivateBody { source: error, .. } => {
                Disposition::Retry(ProxyIndexError::from_read(error))
            }
            // 传输提前结束允许单段重读。范围、总长和超出请求的字节已经与冻结值冲突。
            Self::PartialHeaders { .. } | Self::TotalChanged { .. } => Disposition::Integrity,
            Self::PartLength { source, .. } if !source.is_short() => Disposition::Integrity,
            Self::OfficialRequest { .. }
            | Self::OfficialBody { .. }
            | Self::Status { .. }
            | Self::PartLength { .. } => {
                Disposition::Retry(proxy_index_error::Unavailable2.build())
            }
        }
    }
}

impl DownloadError {
    pub(super) fn stream_failure(&self) -> ProxyIndexError {
        match self.disposition() {
            Disposition::Integrity => proxy_index_error::Integrity2.build(),
            Disposition::Retry(reason) => reason,
            Disposition::NotFound | Disposition::Unavailable => {
                proxy_index_error::Unavailable2.build()
            }
        }
    }

    pub(super) fn disposition(&self) -> Disposition {
        match self {
            Self::Timeout { .. } => Disposition::Retry(proxy_index_error::Unavailable2.build()),
            Self::Part { source, .. } => source.disposition(),
            Self::Slot { .. }
            | Self::Probe { .. }
            | Self::DigestEncoding { .. }
            | Self::UnexpectedFull { .. } => Disposition::Unavailable,
            Self::Overflow { .. } | Self::ArchiveLength { .. } | Self::DigestMismatch { .. } => {
                Disposition::Integrity
            }
        }
    }
}

impl Source {
    async fn request(&self, start: u64, end: u64, total: u64) -> Result<Payload, PartError> {
        let mut request = HeaderMap::new();
        request.insert(RANGE, format!("bytes={start}-{end}").parse().unwrap());
        match self {
            Self::Private {
                client,
                digest,
                index,
                name,
            } => {
                let response = match client
                    .blobs()
                    .stream_range(&ContentDigest::from(digest), &request)
                    .await
                    .attach()
                {
                    Ok(response) => response,
                    // 后续分段也要刷新。若已交付响应头，只能中断当前流，下次请求按新索引处理。
                    Err(missing @ OciError::BlobNotFound { .. }) => {
                        let missing = missing;
                        return Err(match index.confirm_missing(name).await.attach() {
                            Ok(()) => missing.context(part_error::Removed2),
                            Err(reason) => missing.context(part_error::ConfirmMissing2 { reason }),
                        });
                    }
                    Err(error) => return Err(error.context(part_error::PrivateRequest2)),
                };
                collect(
                    response.span(),
                    response
                        .into_stream()
                        .map_err(|source| source.context(part_error::PrivateBody2)),
                    total,
                )
                .await
                .attach()
            }
            Self::Official(client, url) => {
                let response = client
                    .get(url)
                    .headers(request.clone())
                    .send()
                    .await
                    .map_err(|error| error.without_url().context(part_error::OfficialRequest2))?;
                let span =
                    official_span(response.status(), &request, response.headers()).attach()?;
                collect(
                    span,
                    response
                        .bytes_stream()
                        .map_err(|error| error.without_url().context(part_error::OfficialBody2)),
                    total,
                )
                .await
                .attach()
            }
        }
    }
}

fn official_span(
    status: StatusCode,
    request: &HeaderMap,
    headers: &HeaderMap,
) -> Result<ResponseSpan, PartError> {
    match status {
        StatusCode::OK => Ok(ResponseSpan::Full),
        StatusCode::PARTIAL_CONTENT => validate_partial(request, headers)
            .map(ResponseSpan::Partial)
            .context(part_error::PartialHeaders2),
        other => part_error::Status2 { status: other }.fail(),
    }
}

async fn collect(
    span: ResponseSpan,
    mut stream: impl Stream<Item = Result<Bytes, PartError>> + Unpin + Send + 'static,
    total: u64,
) -> Result<Payload, PartError> {
    let ResponseSpan::Partial(range) = span else {
        return Ok(Payload::Full(stream.boxed()));
    };
    let actual = range.total();
    let len = range.length();
    if let Some(mismatch) = LengthMismatch::between(total, actual) {
        return Err(mismatch.context(part_error::TotalChanged2));
    }
    let mut data = Vec::with_capacity(usize::try_from(len).context(part_error::Capacity2)?);
    while let Some(chunk) = stream.try_next().await.attach()? {
        let actual = widen(data.len())
            .checked_add(widen(chunk.len()))
            .context(part_error::Overflow2)?;
        if let Some(mismatch) = LengthMismatch::between(len, actual).filter(|m| !m.is_short()) {
            return Err(mismatch.context(part_error::PartLength2));
        }
        data.extend_from_slice(&chunk);
    }
    if let Some(mismatch) = LengthMismatch::between(len, widen(data.len())) {
        return Err(mismatch.context(part_error::PartLength2));
    }
    Ok(Payload::Range(data.into()))
}

// 同一归档可以并行请求多个分段。每次故障都写入私有诊断，终端只展开一次相同的传播链。
#[derive(Default)]
struct Attempts(Mutex<BTreeMap<String, Vec<(u64, u32)>>>);

impl Attempts {
    fn record(&self, action: &str, offset: u64, attempt: u32, error: &(impl Error2 + 'static)) {
        use crate::diagnostic::render;
        let message = format!("{action}\n{}", render(error));
        private_diagnostic!("offset={offset} attempt={attempt} {message}");
        let mut groups = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let entries = groups.entry(message.clone()).or_default();
        if entries.is_empty() {
            local_notice!("offset={offset} attempt={attempt} {message}");
        }
        entries.push((offset, attempt));
    }
}

impl Drop for Attempts {
    fn drop(&mut self) {
        for (message, entries) in self.0.get_mut().unwrap_or_else(|error| error.into_inner()) {
            if entries.len() > 1 {
                let reason = message.lines().next().unwrap_or_default();
                local_notice!(
                    "{reason} 共 {} 次（偏移量，尝试次序）{entries:?}",
                    entries.len()
                );
            }
        }
    }
}

async fn fetch<F>(
    attempts: &Attempts,
    offset: u64,
    mut request: impl FnMut() -> F,
) -> Result<Payload, DownloadError>
where
    F: Future<Output = Result<Payload, PartError>>,
{
    let mut attempt = 0u32;
    let mut delay = Duration::from_millis(250);
    loop {
        let error = match timeout(TIMEOUT, request()).await {
            Ok(Ok(payload)) => return Ok(payload),
            Ok(Err(source)) => source.context(download_error::Part2 { offset }),
            Err(source) => source.context(download_error::Timeout2 { offset }),
        };
        if attempt == RETRIES || !matches!(error.disposition(), Disposition::Retry(_)) {
            if !matches!(error.disposition(), Disposition::NotFound) {
                diagnostic!(
                    "分段请求最终失败 offset={offset} attempt={}",
                    attempt.saturating_add(1)
                );
            }
            return Err(error);
        }
        attempt = attempt.saturating_add(1);
        attempts.record("重试归档分段", offset, attempt, &error);
        sleep(delay).await;
        delay = delay.saturating_mul(2);
    }
}

#[derive(Clone)]
struct Transfer {
    attempts: Arc<Attempts>,
    source: Source,
    total: u64,
    slots: Arc<Semaphore>,
    archive: Option<Arc<Archive>>,
}

impl Transfer {
    async fn piece(&self, start: u64) -> Result<Piece, DownloadError> {
        let permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .context(download_error::Slot2)?;
        let overflow = download_error::Overflow2 { offset: start }.build();
        let len = PART.min(self.total.checked_sub(start).ok_or(overflow)?);
        let end = start
            .checked_add(len)
            .and_then(|next| next.checked_sub(1))
            .filter(|end| *end >= start)
            .context(download_error::Overflow2 { offset: start })?;
        if let Some(archive) = self.archive.clone() {
            match spawn_blocking(move || archive.read(start, len).attach())
                .await
                .context(download_error::Probe2)
            {
                Ok(Ok(Some(bytes))) => return Ok((Payload::Range(bytes.into()), permit)),
                Ok(Ok(None)) => {}
                Ok(Err(error)) => self
                    .attempts
                    .record("读取残片失败，重新下载", start, 1, &error),
                Err(error) => {
                    self.attempts
                        .record("读取残片的任务失败，重新下载", start, 1, &error)
                }
            }
        }
        let payload = fetch(&self.attempts, start, || {
            self.source.request(start, end, self.total)
        })
        .await
        .attach()?;
        if let Payload::Range(data) = &payload
            && let Some(archive) = self.archive.clone()
        {
            let copy = data.clone();
            match spawn_blocking(move || archive.save(start, &copy).attach())
                .await
                .context(download_error::Probe2)
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    self.attempts
                        .record("写入残片失败，该段仅在内存中交付", start, 1, &error)
                }
                Err(error) => {
                    self.attempts
                        .record("写入残片的任务失败，该段仅在内存中交付", start, 1, &error)
                }
            }
        }
        Ok((payload, permit))
    }
}

impl Downloads {
    pub(super) fn new(store: Option<Store>) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(GLOBAL)),
            store,
        }
    }

    pub(super) async fn stream(
        &self,
        source: Source,
        expected: ArchiveHash,
        size: NonZeroU64,
        progress: impl Fn(u64) + Send + 'static,
    ) -> Result<DownloadStream, DownloadError> {
        let total = size.get();
        let attempts = Arc::new(Attempts::default());
        let archive = if let Some(store) = self.store.clone() {
            let key = expected.clone();
            match spawn_blocking(move || store.reserve(&key, size).attach()).await {
                Ok(Ok(Some(archive))) => Some(Arc::new(archive)),
                Ok(Ok(None)) => None,
                Ok(Err(error)) => {
                    attempts.record("无法预留残片空间，本次仅用内存", 0, 1, &error);
                    None
                }
                Err(error) => {
                    attempts.record(
                        "预留残片空间的任务失败，本次仅用内存",
                        0,
                        1,
                        &error.context(download_error::Probe2),
                    );
                    None
                }
            }
        } else {
            None
        };
        let transfer = Transfer {
            attempts,
            source,
            total,
            slots: self.slots.clone(),
            archive: archive.clone(),
        };
        // 首段可能已保存。交付前用首个缺段探测 Range，避免重启后卡在旧的首段上。
        let count = total.div_ceil(PART);
        let offsets = (0..total).step_by(usize::try_from(PART).expect("固定分段为 2 MiB"));
        let probe = if let Some(archive) = archive.clone() {
            let mut starts = offsets.clone();
            spawn_blocking(move || {
                starts.find(|&start| !archive.contains(start, PART.min(total.abs_diff(start))))
            })
            .await
            .context(download_error::Probe2)?
        } else {
            Some(0)
        };
        let mut first = None;
        if let Some(offset) = probe {
            let (payload, permit) = transfer.piece(offset).await.attach()?;
            match payload {
                Payload::Full(full) => {
                    // 源忽略 Range 时复用这份完整响应。整个下载期间继续占用全局名额。
                    runtime_debug!("改用完整响应下载归档，大小 {total} 字节");
                    let stream = full.map(move |chunk| {
                        let _keep = &permit;
                        chunk.context(download_error::Part2 { offset })
                    });
                    return Ok(verified_stream(stream, expected, total, archive, progress));
                }
                Payload::Range(data) if offset == 0 => first = Some((data, permit)),
                // 非首段已写入残片目录，释放名额供先前的分段使用。
                Payload::Range(_) => {}
            }
        }
        runtime_debug!("开始分段下载，大小 {total} 字节，共 {count} 段");
        let parts = stream::iter(offsets)
            .map(move |offset| {
                let first = first.take();
                let transfer = transfer.clone();
                async move {
                    if let Some(piece) = first {
                        return Ok(piece);
                    }
                    let (payload, permit) = transfer.piece(offset).await.attach()?;
                    match payload {
                        Payload::Range(data) => Ok((data, permit)),
                        Payload::Full(_) => download_error::UnexpectedFull2 { offset }.fail(),
                    }
                }
            })
            .buffered(WINDOW)
            .map(|result| result.map(|(data, _permit)| data));
        // 在组合分段和完整性检查之间擦除流类型，限制嵌套异步刷新带来的类型深度。
        Ok(verified_stream(
            parts.boxed(),
            expected,
            total,
            archive,
            progress,
        ))
    }
}

fn verified_stream(
    parts: impl Stream<Item = Result<Bytes, DownloadError>> + Send + 'static,
    expected: ArchiveHash,
    total: u64,
    archive: Option<Arc<Archive>>,
    progress: impl Fn(u64) + Send + 'static,
) -> DownloadStream {
    let mut sha = Context::new(&SHA256);
    let mut delivered = 0u64;
    // 上游忽略 Range 时可能以较小的 Content-Length 正常结束。流尾也要校验。
    let end = stream::once(async { Ok(None) });
    let verified = parts.map_ok(Some).chain(end).map(move |result| {
        let Some(data) = result.attach()? else {
            return match LengthMismatch::between(total, delivered) {
                None => Ok(Bytes::new()),
                Some(mismatch) => Err(mismatch.context(download_error::ArchiveLength2)),
            };
        };
        let chunk = widen(data.len());
        let length = delivered
            .checked_add(chunk)
            .context(download_error::Overflow2 { offset: delivered })?;
        if let Some(mismatch) = LengthMismatch::between(total, length).filter(|m| !m.is_short()) {
            return Err(mismatch.context(download_error::ArchiveLength2));
        }
        sha.update(&data);
        delivered = length;
        if delivered == total {
            let actual =
                ArchiveHash::parse(&format!("sha256-{}", STANDARD.encode(sha.clone().finish())))
                    .context(download_error::DigestEncoding2)?;
            if let Some(archive) = &archive
                && let Err(error) = archive.discard().context(partial_error::Io2)
            {
                diagnostic!("归档残片清理失败\n{}", error.backtrace().error_message())
            }
            if actual != expected {
                diagnostic!("分段归档摘要不符，停止交付");
                return download_error::DigestMismatch2 {
                    expected: expected.clone(),
                    actual,
                }
                .fail();
            }
            runtime_debug!("归档摘要已验证，大小 {total} 字节");
        }
        progress(chunk);
        Ok(data)
    });
    verified.boxed()
}

impl std::error::Error for LengthMismatch {}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::time::error::Elapsed;

    use axum::{body::Body, http::header::CONTENT_RANGE};
    use http_body_util::BodyExt;
    use nixcache_ghcr::{ContentDigest, reader};
    use ring::digest::digest;
    use tempfile::tempdir;
    use wiremock::{
        Mock, MockServer, Request, ResponseTemplate,
        matchers::{header, method},
    };

    use super::*;
    use crate::server::{live::LiveIndex, partial::clear};
    use nixcache_ghcr::RegistryCredentials;

    fn private(server: &MockServer, digest: ContentDigest) -> Source {
        let client = reader(
            &server.address().to_string(),
            &"another/cache".parse().unwrap(),
            RegistryCredentials::anonymous(),
            Default::default(),
        )
        .unwrap();
        Source::Private {
            client: Arc::new(client),
            digest: NarDigest::parse(digest.as_str()).unwrap(),
            index: CacheIndex::new(
                LiveIndex::fixture(
                    "test:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                    Default::default(),
                ),
                vec![],
                Duration::ZERO,
            ),
            name: NarRequest::parse("00000000000000000000000000000000.nar.zst").unwrap(),
        }
    }

    fn key(data: &[u8]) -> ArchiveHash {
        ArchiveHash::parse(&format!(
            "sha256-{}",
            STANDARD.encode(digest(&SHA256, data))
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn ordered_verified_stream_retries_only_failed_part_and_resumes() {
        let server = MockServer::start().await;
        let data: Vec<_> = (0..THRESHOLD.checked_add(19).unwrap())
            .map(|i| u8::try_from(i.div_euclid(PART)).expect("测试仅有五段"))
            .collect();
        let expected = key(&data);
        let root = tempdir().unwrap();
        let store = Store::new(
            root.path(),
            root.path(),
            THRESHOLD.checked_mul(2).unwrap(),
            Duration::from_secs(60),
        )
        .unwrap();
        let total = widen(data.len());
        let bytes = data.clone();
        store
            .reserve(&expected, NonZeroU64::new(total).unwrap())
            .unwrap()
            .unwrap()
            .save(
                PART,
                &data[usize::try_from(PART).expect("测试分段")
                    ..usize::try_from(PART.checked_mul(2).unwrap()).expect("测试两段")],
            )
            .unwrap();
        let attempts = AtomicUsize::new(0);
        Mock::given(method("GET"))
            .respond_with(move |req: &Request| {
                let range = req.headers["range"].to_str().unwrap();
                let (start, end) = range[6..].split_once('-').unwrap();
                let start = start.parse::<u64>().unwrap();
                let end = end.parse::<u64>().unwrap();
                assert_ne!(start, PART);
                if start == PART.checked_mul(2).unwrap()
                    && attempts
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_add(1))
                        .unwrap()
                        == 0
                {
                    return ResponseTemplate::new(503);
                }
                ResponseTemplate::new(206)
                    .insert_header("content-range", format!("bytes {start}-{end}/{total}"))
                    .set_body_bytes(
                        &bytes[usize::try_from(start).expect("测试分段起点")
                            ..=usize::try_from(end).expect("测试分段终点")],
                    )
            })
            .expect(5)
            .mount(&server)
            .await;
        let downloads = Downloads::new(Some(store));
        let source = Source::Official(Client::new(), server.uri());
        let body = downloads
            .stream(source, expected, NonZeroU64::new(total).unwrap(), |_| {})
            .await
            .unwrap();
        assert_eq!(
            &Body::from_stream(body).collect().await.unwrap().to_bytes()[..],
            &data
        );
        assert_eq!(downloads.slots.available_permits(), GLOBAL);
        assert_eq!(clear(root.path()).unwrap(), (0, 0));
    }

    #[tokio::test]
    async fn private_ranges_use_registry_client_and_verify_digest() {
        let server = MockServer::start().await;
        let data = vec![
            42;
            usize::try_from(PART)
                .expect("测试分段")
                .checked_add(1)
                .unwrap()
        ];
        let digest = ContentDigest::from_bytes(&data);
        let source = private(&server, digest);
        let total = widen(data.len());
        Mock::given(method("GET"))
            .respond_with(move |req: &Request| {
                assert!(
                    req.url
                        .path()
                        .starts_with("/v2/another/cache/nix-cache/blobs/")
                );
                let (start, end) = if req.headers["range"] == "bytes=0-2097151" {
                    (0, PART.checked_sub(1).unwrap())
                } else {
                    (PART, PART)
                };
                ResponseTemplate::new(206)
                    .insert_header("content-range", format!("bytes {start}-{end}/{total}"))
                    .set_body_bytes(vec![
                        42;
                        usize::try_from(
                            end.checked_sub(start).unwrap().checked_add(1).unwrap()
                        )
                        .expect("测试分段")
                    ])
            })
            .expect(2)
            .mount(&server)
            .await;
        let body = Downloads::new(None)
            .stream(source, key(&data), NonZeroU64::new(total).unwrap(), |_| {})
            .await
            .unwrap();
        assert_eq!(
            &Body::from_stream(body).collect().await.unwrap().to_bytes()[..],
            &data
        );
    }

    #[tokio::test]
    async fn private_resume_reuses_only_segments_matching_the_current_digest() {
        let server = MockServer::start().await;
        let root = tempdir().unwrap();
        let store =
            Store::new(root.path(), root.path(), THRESHOLD, Duration::from_secs(60)).unwrap();
        let data = vec![
            42;
            usize::try_from(PART)
                .expect("测试分段")
                .checked_add(1)
                .unwrap()
        ];
        let total = widen(data.len());
        // 上次中断留下的首段有效。旧版本的尾段与新版本只有摘要不同，长度相同。
        let old = vec![7; data.len()];
        store
            .reserve(&key(&old), NonZeroU64::new(total).unwrap())
            .unwrap()
            .unwrap()
            .save(PART, &[7])
            .unwrap();
        store
            .reserve(&key(&data), NonZeroU64::new(total).unwrap())
            .unwrap()
            .unwrap()
            .save(0, &data[..usize::try_from(PART).expect("测试分段")])
            .unwrap();
        Mock::given(method("GET"))
            .and(header("range", format!("bytes={PART}-{PART}")))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-range", format!("bytes {PART}-{PART}/{total}"))
                    .set_body_bytes([42]),
            )
            .expect(1)
            .mount(&server)
            .await;
        let digest = ContentDigest::from_bytes(&data);
        let source = private(&server, digest);
        let body = Downloads::new(Some(store))
            .stream(source, key(&data), NonZeroU64::new(total).unwrap(), |_| {})
            .await
            .unwrap();
        assert_eq!(
            &Body::from_stream(body).collect().await.unwrap().to_bytes()[..],
            &data
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn saved_prefix_can_resume_when_the_upstream_stops_honoring_ranges() {
        let server = MockServer::start().await;
        let data = vec![
            42;
            usize::try_from(PART)
                .expect("测试分段")
                .checked_add(1)
                .unwrap()
        ];
        let expected = key(&data);
        let root = tempdir().unwrap();
        let store =
            Store::new(root.path(), root.path(), THRESHOLD, Duration::from_secs(60)).unwrap();
        store
            .reserve(
                &expected,
                NonZeroU64::new(PART.checked_add(1).unwrap()).unwrap(),
            )
            .unwrap()
            .unwrap()
            .save(0, &data[..usize::try_from(PART).expect("测试分段")])
            .unwrap();
        Mock::given(method("GET"))
            .and(header("range", format!("bytes={PART}-{PART}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(data.clone()))
            .expect(1)
            .mount(&server)
            .await;
        let downloads = Downloads::new(Some(store));
        let source = Source::Official(Client::new(), server.uri());
        let body = downloads
            .stream(
                source,
                expected,
                NonZeroU64::new(PART.checked_add(1).unwrap()).unwrap(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            downloads.slots.available_permits(),
            GLOBAL.checked_sub(1).unwrap()
        );
        assert_eq!(
            &Body::from_stream(body).collect().await.unwrap().to_bytes()[..],
            &data
        );
        assert_eq!(downloads.slots.available_permits(), GLOBAL);
        assert_eq!(clear(root.path()).unwrap(), (0, 0));
    }

    #[tokio::test]
    async fn ignores_range_or_corrupts_content() {
        let server = MockServer::start().await;
        let downloads = Downloads::new(None);
        let source = Source::Official(Client::new(), server.uri());
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes("abc"))
            .mount(&server)
            .await;
        let body = downloads
            .stream(
                source.clone(),
                key(b"abc"),
                NonZeroU64::new(3).unwrap(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            Body::from_stream(body).collect().await.unwrap().to_bytes(),
            "abc"
        );
        let body = downloads
            .stream(
                source.clone(),
                key(b"bad"),
                NonZeroU64::new(3).unwrap(),
                |_| {},
            )
            .await
            .unwrap();
        assert!(matches!(
            body.try_collect::<Vec<_>>().await,
            Err(DownloadError::DigestMismatch { .. })
        ));
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-range", "bytes 0-2/3")
                    .set_body_bytes("bad"),
            )
            .mount(&server)
            .await;
        let body = downloads
            .stream(source, key(b"abc"), NonZeroU64::new(3).unwrap(), |_| {})
            .await
            .unwrap();
        assert!(matches!(
            body.try_collect::<Vec<_>>().await,
            Err(DownloadError::DigestMismatch { .. })
        ));
        assert_eq!(downloads.slots.available_permits(), GLOBAL);
    }

    #[tokio::test]
    async fn full_response_must_not_end_before_expected_size() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes("ab"))
            .mount(&server)
            .await;
        let source = Source::Official(Client::new(), server.uri());
        let body = Downloads::new(None)
            .stream(source, key(b"abc"), NonZeroU64::new(3).unwrap(), |_| {})
            .await
            .unwrap();
        assert!(matches!(
            body.try_collect::<Vec<_>>().await,
            Err(DownloadError::ArchiveLength {
                source: LengthMismatch {
                    expected: 3,
                    actual: 2
                },
                ..
            })
        ));
    }

    #[tokio::test]
    async fn cold_miss_is_quiet_and_unusable_segment_falls_back_to_memory() {
        use std::fs;

        let index = tempdir().unwrap();
        let parent = tempdir().unwrap();
        let store = Store::new(index.path(), parent.path(), 16, Duration::ZERO).unwrap();
        let hash = key(b"body");
        let size = NonZeroU64::new(4).unwrap();
        let archive = store.reserve(&hash, size).unwrap().unwrap();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-range", "bytes 0-3/4")
                    .set_body_bytes(b"body"),
            )
            .expect(2)
            .mount(&server)
            .await;
        let transfer = Transfer {
            attempts: Arc::new(Attempts::default()),
            source: Source::Official(Client::new(), server.uri()),
            total: size.get(),
            slots: Arc::new(Semaphore::new(1)),
            archive: Some(Arc::new(archive)),
        };
        let piece = || async {
            let (Payload::Range(bytes), _permit) = transfer.piece(0).await.unwrap() else {
                panic!("应按范围交付");
            };
            assert_eq!(&bytes[..], b"body");
        };
        piece().await;
        assert!(transfer.attempts.0.lock().unwrap().is_empty());

        // 用同名目录阻止读写，测试不依赖用户权限或磁盘容量。
        let root = fs::read_dir(parent.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let part = root.join(format!("{hash}-{size}/0"));
        fs::remove_file(&part).unwrap();
        fs::create_dir(&part).unwrap();
        piece().await;
        let groups = transfer.attempts.0.lock().unwrap();
        assert_eq!(groups.len(), 2);
        for action in ["读取残片失败，重新下载", "写入残片失败，该段仅在内存中交付"]
        {
            assert!(groups.iter().any(|(trace, entries)| trace.contains(action)
                && trace.contains("partial.rs:")
                && entries == &[(0, 1)]));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn successful_retry_preserves_every_offset() {
        let attempts = Attempts::default();
        for offset in [0, PART] {
            let mut first = true;
            let result = fetch(&attempts, offset, || {
                let fail = std::mem::take(&mut first);
                async move {
                    if fail {
                        part_error::Status2 {
                            status: StatusCode::GATEWAY_TIMEOUT,
                        }
                        .fail()
                    } else {
                        Ok(Payload::Range(Bytes::from_static(b"test")))
                    }
                }
            })
            .await;
            assert!(result.is_ok());
        }
        let groups = attempts.0.lock().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups.values().next().unwrap(), &[(0, 1), (PART, 1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_exhaustion_preserves_the_elapsed_error_and_offset() {
        let mut requests = 0u32;
        let result = fetch(&Attempts::default(), PART, || {
            requests = requests.checked_add(1).unwrap();
            pending()
        })
        .await;
        assert_eq!(requests, RETRIES.checked_add(1).unwrap());
        let Err(DownloadError::Timeout { offset, source, .. }) = result else {
            panic!("分段重试耗尽后应返回超时来源");
        };
        assert_eq!(offset, PART);
        let _: Elapsed = source;
    }

    #[tokio::test]
    async fn missing_blob_requires_confirmation_and_never_retries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .expect(2)
            .mount(&server)
            .await;
        let downloads = Downloads::new(None);
        let source = private(&server, ContentDigest::from_bytes(b"abc"));
        let result = downloads
            .stream(
                source.clone(),
                key(b"abc"),
                NonZeroU64::new(3).unwrap(),
                |_| {},
            )
            .await;
        let Err(error) = result else {
            panic!("已撤下的归档不应交付正文")
        };
        assert!(matches!(error.disposition(), Disposition::NotFound));
        assert!(matches!(
            error,
            DownloadError::Part {
                offset: 0,
                source: PartError::Removed {
                    source: OciError::BlobNotFound { .. },
                    ..
                },
                ..
            }
        ));

        // 文件名没有 Store 哈希时，索引不能证明归档已撤下。
        let mut unconfirmed = source;
        let Source::Private { name, .. } = &mut unconfirmed else {
            unreachable!()
        };
        *name = NarRequest::parse("archive.nar.zst").unwrap();
        let result = downloads
            .stream(
                unconfirmed,
                key(b"abc"),
                NonZeroU64::new(3).unwrap(),
                |_| {},
            )
            .await;
        let Err(error) = result else {
            panic!("没有确认索引状态却返回了正文")
        };
        assert!(matches!(error.disposition(), Disposition::Integrity));
        assert!(matches!(
            error,
            DownloadError::Part {
                offset: 0,
                source: PartError::ConfirmMissing {
                    source,
                    reason: ProxyIndexError::Integrity { .. },
                    ..
                },
                ..
            } if matches!(*source, OciError::BlobNotFound { .. })
        ));
    }

    #[tokio::test]
    async fn private_invalid_headers_stop_before_retrying() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes("abc"))
            .expect(1)
            .mount(&server)
            .await;
        let source = private(&server, ContentDigest::from_bytes(b"abc"));
        let result = Downloads::new(None)
            .stream(source, key(b"abc"), NonZeroU64::new(3).unwrap(), |_| {})
            .await;
        let Err(error) = result else {
            panic!("缺少 Content-Range 却开始交付")
        };
        assert!(matches!(error.disposition(), Disposition::Integrity));
        assert!(matches!(
            error,
            DownloadError::Part {
                offset: 0,
                source: PartError::PrivateRequest {
                    source: OciError::InvalidDescriptor { .. },
                    ..
                },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn full_stream_preserves_late_registry_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes("abc"))
            .mount(&server)
            .await;
        // 归档自己的摘要正确，注册表在流尾发现响应与请求的 OCI 摘要不同。
        let source = private(&server, ContentDigest::from_bytes(b"bad"));
        let stream = Downloads::new(None)
            .stream(source, key(b"abc"), NonZeroU64::new(3).unwrap(), |_| {})
            .await
            .unwrap();
        let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
        assert!(matches!(
            error.disposition(),
            Disposition::Retry(ProxyIndexError::Integrity { .. })
        ));
        assert!(matches!(
            error.stream_failure(),
            ProxyIndexError::Integrity { .. }
        ));
        assert!(matches!(
            error,
            DownloadError::Part {
                offset: 0,
                source: PartError::PrivateBody {
                    source: OciError::DigestMismatch { .. },
                    ..
                },
                ..
            }
        ));
    }

    async fn invalid_part(range: &'static str, data: &'static [u8]) -> PartError {
        let mut req = HeaderMap::new();
        req.insert(RANGE, "bytes=0-2".parse().unwrap());
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_RANGE, range.parse().unwrap());
        headers.insert("content-length", "3".parse().unwrap());
        let stream = stream::iter([Ok(Bytes::from_static(data))]);
        let span = match official_span(StatusCode::PARTIAL_CONTENT, &req, &headers) {
            Ok(span) => span,
            Err(e) => return e,
        };
        match collect(span, stream, 3).await {
            Err(error) => error,
            Ok(_) => panic!("接受了无效分段"),
        }
    }

    #[tokio::test]
    async fn distinguishes_changed_total_bad_headers_and_wrong_body_length() {
        for (range, bytes) in [
            ("bytes 0-2/4", b"abc".as_slice()),
            ("bytes 1-3/4", b"abc"),
            ("bytes 0-2/3", b"abcd"),
        ] {
            assert!(matches!(
                invalid_part(range, bytes).await.disposition(),
                Disposition::Integrity
            ));
        }
        assert!(matches!(
            invalid_part("bytes 0-2/3", b"ab").await.disposition(),
            Disposition::Retry(_)
        ));
        assert!(matches!(
            invalid_part("bytes 0-2/4", b"abc").await,
            PartError::TotalChanged {
                source: LengthMismatch {
                    expected: 3,
                    actual: 4
                },
                ..
            }
        ));
        assert!(matches!(
            invalid_part("bytes 1-3/4", b"abc").await,
            PartError::PartialHeaders {
                source: OciError::InvalidDescriptor { .. },
                ..
            }
        ));
        assert!(matches!(
            invalid_part("bytes 0-2/3", b"ab").await,
            PartError::PartLength {
                source: LengthMismatch {
                    expected: 3,
                    actual: 2
                },
                ..
            }
        ));
        assert!(matches!(
            invalid_part("bytes 0-2/3", b"abcd").await,
            PartError::PartLength {
                source: LengthMismatch {
                    expected: 3,
                    actual: 4
                },
                ..
            }
        ));
    }
}
