//! 大归档按范围重试并顺序交付。每个待交付分段都占一个全局名额。
use error2::prelude::*;
use nixcache_core::widen;
use std::{fmt, num::NonZeroU64, sync::Arc, time::Duration};

use axum::http::{HeaderMap, StatusCode, header::RANGE};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use nixcache_core::{NarDigest, signature::nix32};
use nixcache_ghcr::{
    ContentDigest, OciClient, OciError, ReqwestTransport, range::validate_partial,
};
use reqwest::Client;
use ring::digest::{Context, SHA256};
use thiserror::Error;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::spawn_blocking,
    time::{sleep, timeout},
};
use tracing::{error, info, warn};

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
    pub(super) fn parse(text: &str) -> Option<Self> {
        nix32(text).map(Self)
    }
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
#[derive(Debug, Error)]
#[error("注册表缺少归档")]
pub(super) struct MissingBlob(#[source] OciError);

#[derive(Debug, Error)]
#[error("预期 {expected} 字节，收到 {actual} 字节")]
pub(super) struct LengthMismatch {
    expected: u64,
    actual: u64,
}
impl LengthMismatch {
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
        name: String,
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
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Disposition {
    Retry(ProxyIndexError),
    NotFound,
    Integrity,
    Unavailable,
}

impl PartError {
    fn disposition(&self) -> Disposition {
        match self {
            Self::Overflow | Self::Capacity(_) => Disposition::Integrity,
            Self::Removed(_) => Disposition::NotFound,
            Self::ConfirmMissing { reason, .. } => match reason {
                ProxyIndexError::Integrity => Disposition::Integrity,
                ProxyIndexError::Isolated
                | ProxyIndexError::Unavailable
                | ProxyIndexError::Archive => Disposition::Unavailable,
            },
            Self::PrivateRequest(error) => match ProxyIndexError::from_read(error) {
                ProxyIndexError::Integrity => Disposition::Integrity,
                ProxyIndexError::Isolated
                | ProxyIndexError::Unavailable
                | ProxyIndexError::Archive => Disposition::Retry(ProxyIndexError::Unavailable),
            },
            // 正文出错仍允许重读，若交付中最终失败，健康状态取决于实际的 OCI 错误。
            Self::PrivateBody(error) => Disposition::Retry(ProxyIndexError::from_read(error)),
            Self::OfficialRequest(_)
            | Self::OfficialBody(_)
            | Self::Status(_)
            | Self::PartialHeaders(_)
            | Self::TotalChanged(_)
            | Self::PartLength(_) => Disposition::Retry(ProxyIndexError::Unavailable),
        }
    }
}

impl DownloadError {
    pub(super) fn stream_failure(&self) -> ProxyIndexError {
        match self.disposition() {
            Disposition::Integrity => ProxyIndexError::Integrity,
            Disposition::Retry(reason) => reason,
            Disposition::NotFound | Disposition::Unavailable => ProxyIndexError::Unavailable,
        }
    }

    pub(super) fn disposition(&self) -> Disposition {
        match self {
            Self::Timeout { .. } => Disposition::Retry(ProxyIndexError::Unavailable),
            Self::Part { source, .. } => source.disposition(),
            Self::Slot(_) | Self::Probe(_) | Self::DigestEncoding | Self::UnexpectedFull { .. } => {
                Disposition::Unavailable
            }
            Self::Overflow { .. } | Self::ArchiveLength(_) | Self::DigestMismatch { .. } => {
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
                        let missing = MissingBlob(missing);
                        return Err(match index.confirm_missing(name).await {
                            Ok(()) => PartError::Removed(missing),
                            Err(reason) => PartError::ConfirmMissing { missing, reason },
                        });
                    }
                    Err(error) => return Err(PartError::PrivateRequest(error)),
                };
                collect(
                    response.status,
                    &request,
                    &response.headers,
                    response.stream.map_err(PartError::PrivateBody),
                    total,
                )
                .await
            }
            Self::Official(client, url) => {
                let response = client
                    .get(url)
                    .headers(request.clone())
                    .send()
                    .await
                    .map_err(|error| PartError::OfficialRequest(error.without_url()))?;
                let headers = response.headers().clone();
                collect(
                    response.status(),
                    &request,
                    &headers,
                    response
                        .bytes_stream()
                        .map_err(|error| PartError::OfficialBody(error.without_url())),
                    total,
                )
                .await
            }
        }
    }
}

async fn collect(
    status: StatusCode,
    request: &HeaderMap,
    headers: &HeaderMap,
    mut stream: impl Stream<Item = Result<Bytes, PartError>> + Unpin + Send + 'static,
    total: u64,
) -> Result<Payload, PartError> {
    match status {
        StatusCode::OK => return Ok(Payload::Full(stream.boxed())),
        StatusCode::PARTIAL_CONTENT => {}
        other => return Err(PartError::Status(other)),
    }
    let range = validate_partial(request, headers).map_err(PartError::PartialHeaders)?;
    let actual = range.total();
    let len = range.length();
    if let Some(mismatch) = LengthMismatch::between(total, actual) {
        return Err(PartError::TotalChanged(mismatch));
    }
    let mut data = Vec::with_capacity(usize::try_from(len)?);
    while let Some(chunk) = stream.try_next().await? {
        let actual = widen(data.len())
            .checked_add(widen(chunk.len()))
            .ok_or(PartError::Overflow)?;
        if let Some(mismatch) = LengthMismatch::between(len, actual).filter(|m| !m.is_short()) {
            return Err(PartError::PartLength(mismatch));
        }
        data.extend_from_slice(&chunk);
    }
    if let Some(mismatch) = LengthMismatch::between(len, widen(data.len())) {
        return Err(PartError::PartLength(mismatch));
    }
    Ok(Payload::Range(data.into()))
}

async fn fetch<F>(offset: u64, mut request: impl FnMut() -> F) -> Result<Payload, DownloadError>
where
    F: Future<Output = Result<Payload, PartError>>,
{
    let mut attempt = 0u32;
    let mut delay = Duration::from_millis(250);
    loop {
        let error = match timeout(TIMEOUT, request()).await {
            Ok(Ok(payload)) => return Ok(payload),
            Ok(Err(source)) => DownloadError::Part { offset, source },
            Err(source) => DownloadError::Timeout { offset, source },
        };
        if attempt == RETRIES || !matches!(error.disposition(), Disposition::Retry(_)) {
            return Err(error);
        }
        attempt = attempt.saturating_add(1);
        warn!("重试归档分段 offset={offset} attempt={attempt}");
        sleep(delay).await;
        delay = delay.saturating_mul(2);
    }
}

#[derive(Clone)]
struct Transfer {
    source: Source,
    total: u64,
    slots: Arc<Semaphore>,
    archive: Option<Arc<Archive>>,
}

impl Transfer {
    async fn piece(&self, start: u64) -> Result<Piece, DownloadError> {
        let permit = self.slots.clone().acquire_owned().await?;
        let overflow = DownloadError::Overflow { offset: start };
        let len = PART.min(self.total.checked_sub(start).ok_or(overflow)?);
        let end = start
            .checked_add(len)
            .and_then(|next| next.checked_sub(1))
            .filter(|end| *end >= start)
            .ok_or(DownloadError::Overflow { offset: start })?;
        if let Some(archive) = self.archive.clone()
            && let Ok(Some(bytes)) = spawn_blocking(move || archive.read(start, len)).await
        {
            return Ok((Payload::Range(bytes.into()), permit));
        }
        let payload = fetch(start, || self.source.request(start, end, self.total)).await?;
        if let Payload::Range(data) = &payload
            && let Some(archive) = self.archive.clone()
        {
            let copy = data.clone();
            if !matches!(
                spawn_blocking(move || archive.save(start, &copy)).await,
                Ok(Ok(()))
            ) {
                warn!("写入残片失败，该段仅在进程内交付");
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
        let archive = if let Some(store) = self.store.clone() {
            let key = expected.clone();
            match spawn_blocking(move || store.reserve(&key, size)).await {
                Ok(Ok(Some(archive))) => Some(Arc::new(archive)),
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                    warn!("无法预留残片空间或归档忙，本次仅用进程内存");
                    None
                }
            }
        } else {
            None
        };
        let transfer = Transfer {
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
            .await?
        } else {
            Some(0)
        };
        let mut first = None;
        if let Some(offset) = probe {
            let (payload, permit) = transfer.piece(offset).await?;
            match payload {
                Payload::Full(full) => {
                    // 源忽略 Range 时复用这份完整响应。整个下载期间继续占用全局名额。
                    let stream = full.map(move |chunk| {
                        let _keep = &permit;
                        chunk.map_err(|source| DownloadError::Part { offset, source })
                    });
                    return Ok(verified_stream(stream, expected, total, archive, progress));
                }
                Payload::Range(data) if offset == 0 => first = Some((data, permit)),
                // 非首段已写入残片目录，释放名额供先前的分段使用。
                Payload::Range(_) => {}
            }
        }
        info!("开始分段下载 size={total} parts={count}");
        let parts = stream::iter(offsets)
            .map(move |offset| {
                let first = first.take();
                let transfer = transfer.clone();
                async move {
                    if let Some(piece) = first {
                        return Ok(piece);
                    }
                    let (payload, permit) = transfer.piece(offset).await?;
                    match payload {
                        Payload::Range(data) => Ok((data, permit)),
                        Payload::Full(_) => Err(DownloadError::UnexpectedFull { offset }),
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
        let Some(data) = result? else {
            return match LengthMismatch::between(total, delivered) {
                None => Ok(Bytes::new()),
                Some(mismatch) => Err(DownloadError::ArchiveLength(mismatch)),
            };
        };
        let chunk = widen(data.len());
        let length = delivered
            .checked_add(chunk)
            .ok_or(DownloadError::Overflow { offset: delivered })?;
        if let Some(mismatch) = LengthMismatch::between(total, length).filter(|m| !m.is_short()) {
            return Err(DownloadError::ArchiveLength(mismatch));
        }
        sha.update(&data);
        delivered = length;
        if delivered == total {
            let actual =
                ArchiveHash::parse(&format!("sha256-{}", STANDARD.encode(sha.clone().finish())))
                    .ok_or(DownloadError::DigestEncoding)?;
            if let Some(archive) = &archive
                && archive.discard().is_err()
            {
                warn!("归档残片清理失败")
            }
            if actual != expected {
                error!("分段归档摘要不符，停止交付");
                return Err(DownloadError::DigestMismatch {
                    expected: expected.clone(),
                    actual,
                });
            }
            info!("分段下载摘要已验证 size={total}");
        }
        progress(chunk);
        Ok(data)
    });
    verified.boxed()
}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::time::error::Elapsed;

    use axum::{body::Body, http::header::CONTENT_RANGE};
    use http_body_util::BodyExt;
    use nixcache_ghcr::{ContentDigest, create_tokio_reqwest_client};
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
        let client = create_tokio_reqwest_client(
            &server.address().to_string(),
            &"another/cache".parse().unwrap(),
            RegistryCredentials::anonymous(),
            false,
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
            name: "00000000000000000000000000000000.nar.zst".into(),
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
            Err(DownloadError::ArchiveLength(LengthMismatch {
                expected: 3,
                actual: 2
            }))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn retry_exhaustion_preserves_the_elapsed_error_and_offset() {
        let mut requests = 0u32;
        let result = fetch(PART, || {
            requests = requests.checked_add(1).unwrap();
            pending()
        })
        .await;
        assert_eq!(requests, RETRIES.checked_add(1).unwrap());
        let Err(DownloadError::Timeout { offset, source }) = result else {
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
        assert_eq!(error.disposition(), Disposition::NotFound);
        assert!(matches!(
            error,
            DownloadError::Part {
                offset: 0,
                source: PartError::Removed(MissingBlob(OciError::BlobNotFound { .. }))
            }
        ));

        // 文件名没有 Store 哈希时，索引不能证明归档已撤下。
        let mut unconfirmed = source;
        let Source::Private { name, .. } = &mut unconfirmed else {
            unreachable!()
        };
        *name = "archive.nar.zst".into();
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
        assert_eq!(error.disposition(), Disposition::Integrity);
        assert!(matches!(
            error,
            DownloadError::Part {
                offset: 0,
                source: PartError::ConfirmMissing {
                    missing: MissingBlob(OciError::BlobNotFound { .. }),
                    reason: ProxyIndexError::Integrity
                }
            }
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
        assert_eq!(error.disposition(), Disposition::Integrity);
        assert!(matches!(
            error,
            DownloadError::Part {
                offset: 0,
                source: PartError::PrivateRequest(OciError::InvalidDescriptor { .. })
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
        assert_eq!(
            error.disposition(),
            Disposition::Retry(ProxyIndexError::Integrity)
        );
        assert_eq!(error.stream_failure(), ProxyIndexError::Integrity);
        assert!(matches!(
            error,
            DownloadError::Part {
                offset: 0,
                source: PartError::PrivateBody(OciError::DigestMismatch { .. })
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
        match collect(StatusCode::PARTIAL_CONTENT, &req, &headers, stream, 3).await {
            Err(error) => error,
            Ok(_) => panic!("接受了无效分段"),
        }
    }

    #[tokio::test]
    async fn distinguishes_changed_total_bad_headers_and_wrong_body_length() {
        assert!(matches!(
            invalid_part("bytes 0-2/4", b"abc").await,
            PartError::TotalChanged(LengthMismatch {
                expected: 3,
                actual: 4
            })
        ));
        assert!(matches!(
            invalid_part("bytes 1-3/4", b"abc").await,
            PartError::PartialHeaders(OciError::InvalidDescriptor { .. })
        ));
        assert!(matches!(
            invalid_part("bytes 0-2/3", b"ab").await,
            PartError::PartLength(LengthMismatch {
                expected: 3,
                actual: 2
            })
        ));
        assert!(matches!(
            invalid_part("bytes 0-2/3", b"abcd").await,
            PartError::PartLength(LengthMismatch {
                expected: 3,
                actual: 4
            })
        ));
    }
}
