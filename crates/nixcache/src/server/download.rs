//! 大归档按范围重试并顺序交付。每个待交付分段都占一个全局名额。
use std::{
    error::Error,
    io::{self, ErrorKind},
    sync::Arc,
    time::Duration,
};

use axum::{
    body::Body,
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_RANGE, RANGE},
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use nixcache_core::NarDigest;
use nixcache_ghcr::{OciClient, OciError, ReqwestTransport, range::validate_partial};
use reqwest::Client;
use ring::digest::{Context, SHA256};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::spawn_blocking,
    time::{sleep, timeout},
};
use tracing::{error, info, warn};

use super::{
    error::ProxyIndexError,
    index::CacheIndex,
    partial::{Archive, Store},
};
use crate::receipt::nix32;

// 个人设备的下载窗口。压缩后至少 8 MiB，单文件最多 8 个 2 MiB 分段，进程合计 16 个。
pub(super) const THRESHOLD: u64 = 8 * 1024 * 1024;
const PART: u64 = 2 * 1024 * 1024;
const WINDOW: usize = 8;
const GLOBAL: usize = 16;
// 故障最多再试五次，沿用注册表读取的超时，先等 250 ms 再逐次翻倍。
const RETRIES: u32 = 5;
const TIMEOUT: Duration = Duration::from_secs(120);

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

enum Payload {
    Range(Bytes),
    Full(Body),
}

type Piece = (Payload, OwnedSemaphorePermit);

impl Source {
    async fn request(&self, start: u64, end: u64, total: u64) -> io::Result<Payload> {
        let mut request = HeaderMap::new();
        request.insert(RANGE, format!("bytes={start}-{end}").parse().unwrap());
        match self {
            Self::Private {
                client,
                digest,
                index,
                name,
            } => {
                let response = match client.blobs().stream_range(digest, &request).await {
                    Ok(response) => response,
                    // 后续分段也要刷新。若已交付响应头，只能中断当前流，下次请求按新索引处理。
                    Err(OciError::BlobNotFound { .. }) => {
                        return Err(match index.confirm_missing(name).await {
                            Ok(()) => io::Error::new(ErrorKind::NotFound, "归档已撤下"),
                            Err(ProxyIndexError::Integrity) => {
                                io::Error::new(ErrorKind::InvalidData, "索引校验失败")
                            }
                            Err(
                                ProxyIndexError::Isolated
                                | ProxyIndexError::Unavailable
                                | ProxyIndexError::Archive,
                            ) => io::Error::new(ErrorKind::ConnectionAborted, "无法确认归档状态"),
                        });
                    }
                    Err(e) => {
                        return Err(match ProxyIndexError::from_read(&e) {
                            ProxyIndexError::Integrity => io::Error::new(ErrorKind::InvalidData, e),
                            ProxyIndexError::Isolated
                            | ProxyIndexError::Unavailable
                            | ProxyIndexError::Archive => io::Error::other(e),
                        });
                    }
                };
                collect(
                    response.status,
                    &request,
                    &response.headers,
                    response.stream,
                    total,
                    end - start + 1,
                )
                .await
            }
            Self::Official(client, url) => {
                let response = client
                    .get(url)
                    .headers(request.clone())
                    .send()
                    .await
                    .map_err(|error| io::Error::other(error.without_url()))?;
                let headers = response.headers().clone();
                collect(
                    response.status(),
                    &request,
                    &headers,
                    response.bytes_stream(),
                    total,
                    end - start + 1,
                )
                .await
            }
        }
    }
}

fn failed() -> io::Error {
    io::Error::other("归档分段读取失败")
}

async fn collect<E: Error + Send + Sync + 'static>(
    status: StatusCode,
    request: &HeaderMap,
    headers: &HeaderMap,
    mut stream: impl Stream<Item = Result<Bytes, E>> + Unpin + Send + 'static,
    total: u64,
    len: u64,
) -> io::Result<Payload> {
    if status == StatusCode::OK {
        return Ok(Payload::Full(Body::from_stream(stream)));
    }
    if status != StatusCode::PARTIAL_CONTENT
        || validate_partial(request, headers).is_err()
        || headers[CONTENT_RANGE]
            .to_str()
            .ok()
            .and_then(|s| s.rsplit_once('/'))
            .and_then(|(_, n)| n.parse().ok())
            != Some(total)
    {
        return Err(failed());
    }
    let mut data = Vec::with_capacity(len as usize);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(io::Error::other)?;
        if data.len() + chunk.len() > len as usize {
            return Err(failed());
        }
        data.extend_from_slice(&chunk);
    }
    if data.len() != len as usize {
        return Err(failed());
    }
    Ok(Payload::Range(data.into()))
}

#[derive(Clone)]
struct Transfer {
    source: Source,
    total: u64,
    slots: Arc<Semaphore>,
    archive: Option<Arc<Archive>>,
}

impl Transfer {
    async fn piece(&self, start: u64) -> io::Result<Piece> {
        let permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(io::Error::other)?;
        let len = PART.min(self.total - start);
        if let Some(archive) = self.archive.clone()
            && let Ok(Some(bytes)) = spawn_blocking(move || archive.read(start, len)).await
        {
            return Ok((Payload::Range(bytes.into()), permit));
        }
        for attempt in 0..=RETRIES {
            if attempt > 0 {
                warn!("重试归档分段 offset={start} attempt={attempt}");
                sleep(Duration::from_millis(250 << (attempt - 1))).await;
            }
            match timeout(
                TIMEOUT,
                self.source.request(start, start + len - 1, self.total),
            )
            .await
            {
                Ok(Ok(Payload::Range(data))) => {
                    if let Some(archive) = self.archive.clone() {
                        let copy = data.clone();
                        if !matches!(
                            spawn_blocking(move || archive.save(start, &copy)).await,
                            Ok(Ok(()))
                        ) {
                            warn!("写入残片失败，该段仅在进程内交付");
                        }
                    }
                    return Ok((Payload::Range(data), permit));
                }
                Ok(Ok(full)) => return Ok((full, permit)),
                Ok(Err(err))
                    if matches!(
                        err.kind(),
                        ErrorKind::InvalidData | ErrorKind::NotFound | ErrorKind::ConnectionAborted
                    ) =>
                {
                    return Err(err);
                }
                Ok(Err(error)) if attempt == RETRIES => return Err(error),
                Err(error) if attempt == RETRIES => return Err(io::Error::other(error)),
                Ok(Err(_)) | Err(_) => continue,
            }
        }
        Err(failed())
    }
}

impl Downloads {
    pub(super) fn new(store: Option<Store>) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(GLOBAL)),
            store,
        }
    }

    pub(super) async fn body(
        &self,
        source: Source,
        expected: String,
        total: u64,
        progress: impl Fn(u64) + Send + 'static,
    ) -> io::Result<Body> {
        let archive = if let Some(store) = self.store.clone() {
            let key = expected.clone();
            match spawn_blocking(move || store.reserve(&key, total)).await {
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
        let probe = if let Some(archive) = archive.clone() {
            spawn_blocking(move || {
                (0..count).find(|i| {
                    let start = i * PART;
                    !archive.contains(start, PART.min(total - start))
                })
            })
            .await
            .map_err(io::Error::other)?
        } else {
            Some(0)
        };
        let mut first = None;
        if let Some(index) = probe {
            let (payload, permit) = transfer.piece(index * PART).await?;
            match payload {
                Payload::Full(body) => {
                    // 源忽略 Range 时复用这份完整响应。整个下载期间继续占用全局名额。
                    let stream = body.into_data_stream().map(move |chunk| {
                        let _keep = &permit;
                        chunk.map_err(io::Error::other)
                    });
                    return Ok(verified_body(stream, expected, total, archive, progress));
                }
                Payload::Range(data) if index == 0 => first = Some((data, permit)),
                // 非首段已写入残片目录，释放名额供先前的分段使用。
                Payload::Range(_) => {}
            }
        }
        info!("开始分段下载 size={total} parts={count}");
        let parts = stream::iter(0..count)
            .map(move |i| {
                let first = first.take();
                let transfer = transfer.clone();
                async move {
                    if let Some(piece) = first {
                        return Ok(piece);
                    }
                    let (payload, permit) = transfer.piece(i * PART).await?;
                    match payload {
                        Payload::Range(data) => Ok((data, permit)),
                        Payload::Full(_) => Err(failed()),
                    }
                }
            })
            .buffered(WINDOW)
            .map(|result| result.map(|(data, _permit)| data));
        // 在组合分段和完整性检查之间擦除流类型，限制嵌套异步刷新带来的类型深度。
        Ok(verified_body(
            parts.boxed(),
            expected,
            total,
            archive,
            progress,
        ))
    }
}

fn verified_body(
    parts: impl Stream<Item = io::Result<Bytes>> + Send + 'static,
    expected: String,
    total: u64,
    archive: Option<Arc<Archive>>,
    progress: impl Fn(u64) + Send + 'static,
) -> Body {
    let mut sha = Context::new(&SHA256);
    let mut delivered = 0;
    // 上游忽略 Range 时可能以较小的 Content-Length 正常结束。流尾也要校验。
    let end = stream::once(async { Ok(None) });
    let verified = parts.map_ok(Some).chain(end).map(move |result| {
        let Some(data) = result? else {
            return if delivered == total {
                Ok(Bytes::new())
            } else {
                Err(io::Error::new(ErrorKind::InvalidData, "归档短于预期大小"))
            };
        };
        if data.len() as u64 > total - delivered {
            return Err(io::Error::new(ErrorKind::InvalidData, "归档超过预期大小"));
        }
        sha.update(&data);
        delivered += data.len() as u64;
        if delivered == total {
            let actual = nix32(&format!("sha256-{}", STANDARD.encode(sha.clone().finish())))
                .map_err(io::Error::other)?;
            if let Some(archive) = &archive
                && archive.discard().is_err()
            {
                warn!("归档残片清理失败")
            }
            if actual != expected {
                error!("分段归档摘要不符，停止交付");
                return Err(io::Error::new(ErrorKind::InvalidData, "归档摘要不符"));
            }
            info!("分段下载摘要已验证 size={total}");
        }
        progress(data.len() as u64);
        Ok(data)
    });
    Body::from_stream(verified)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    fn private(client: OciClient<ReqwestTransport>, digest: ContentDigest) -> Source {
        Source::Private {
            client: Arc::new(client),
            digest: NarDigest::parse(digest.as_str()).unwrap(),
            index: CacheIndex::new(
                LiveIndex::fixture("test", Default::default()),
                vec![],
                Duration::ZERO,
            ),
            name: "00000000000000000000000000000000.nar.zst".into(),
        }
    }

    fn key(data: &[u8]) -> String {
        nix32(&format!(
            "sha256-{}",
            STANDARD.encode(digest(&SHA256, data))
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn ordered_verified_stream_retries_only_failed_part_and_resumes() {
        let server = MockServer::start().await;
        let data: Vec<_> = (0..THRESHOLD + 19).map(|i| (i / PART) as u8).collect();
        let expected = key(&data);
        let root = tempdir().unwrap();
        let store = Store::new(
            root.path(),
            root.path(),
            2 * THRESHOLD,
            Duration::from_secs(60),
        )
        .unwrap();
        let total = data.len() as u64;
        let bytes = data.clone();
        store
            .reserve(&expected, total)
            .unwrap()
            .unwrap()
            .save(PART, &data[PART as usize..(2 * PART) as usize])
            .unwrap();
        let attempts = AtomicUsize::new(0);
        Mock::given(method("GET"))
            .respond_with(move |req: &Request| {
                let range = req.headers["range"].to_str().unwrap();
                let (start, end) = range[6..].split_once('-').unwrap();
                let start = start.parse::<u64>().unwrap();
                let end = end.parse::<u64>().unwrap();
                assert_ne!(start, PART);
                if start == 2 * PART && attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return ResponseTemplate::new(503);
                }
                ResponseTemplate::new(206)
                    .insert_header("content-range", format!("bytes {start}-{end}/{total}"))
                    .set_body_bytes(&bytes[start as usize..=end as usize])
            })
            .expect(5)
            .mount(&server)
            .await;
        let downloads = Downloads::new(Some(store));
        let source = Source::Official(Client::new(), server.uri());
        let body = downloads
            .body(source, expected, total, |_| {})
            .await
            .unwrap();
        assert_eq!(&body.collect().await.unwrap().to_bytes()[..], &data);
        assert_eq!(downloads.slots.available_permits(), GLOBAL);
        assert_eq!(clear(root.path()).unwrap(), (0, 0));
    }

    #[tokio::test]
    async fn private_ranges_use_registry_client_and_verify_digest() {
        let server = MockServer::start().await;
        let client = create_tokio_reqwest_client(
            &server.address().to_string(),
            "another/cache",
            "",
            false,
            Default::default(),
        )
        .unwrap();
        let data = vec![42; PART as usize + 1];
        let digest = ContentDigest::from_bytes(&data);
        let source = private(client, digest);
        let total = data.len() as u64;
        Mock::given(method("GET"))
            .respond_with(move |req: &Request| {
                assert!(
                    req.url
                        .path()
                        .starts_with("/v2/another/cache/nix-cache/blobs/")
                );
                let (start, end) = if req.headers["range"] == "bytes=0-2097151" {
                    (0, PART - 1)
                } else {
                    (PART, PART)
                };
                ResponseTemplate::new(206)
                    .insert_header("content-range", format!("bytes {start}-{end}/{total}"))
                    .set_body_bytes(vec![42; (end - start + 1) as usize])
            })
            .expect(2)
            .mount(&server)
            .await;
        let body = Downloads::new(None)
            .body(source, key(&data), total, |_| {})
            .await
            .unwrap();
        assert_eq!(&body.collect().await.unwrap().to_bytes()[..], &data);
    }

    #[tokio::test]
    async fn private_resume_reuses_only_segments_matching_the_current_digest() {
        let server = MockServer::start().await;
        let client = create_tokio_reqwest_client(
            &server.address().to_string(),
            "another/cache",
            "",
            false,
            Default::default(),
        )
        .unwrap();
        let root = tempdir().unwrap();
        let store =
            Store::new(root.path(), root.path(), THRESHOLD, Duration::from_secs(60)).unwrap();
        let data = vec![42; PART as usize + 1];
        let total = data.len() as u64;
        // 上次中断留下的首段有效。旧版本的尾段与新版本只有摘要不同，长度相同。
        let old = vec![7; data.len()];
        store
            .reserve(&key(&old), total)
            .unwrap()
            .unwrap()
            .save(PART, &[7])
            .unwrap();
        store
            .reserve(&key(&data), total)
            .unwrap()
            .unwrap()
            .save(0, &data[..PART as usize])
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
        let source = private(client, digest);
        let body = Downloads::new(Some(store))
            .body(source, key(&data), total, |_| {})
            .await
            .unwrap();
        assert_eq!(&body.collect().await.unwrap().to_bytes()[..], &data);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn saved_prefix_can_resume_when_the_upstream_stops_honoring_ranges() {
        let server = MockServer::start().await;
        let data = vec![42; PART as usize + 1];
        let expected = key(&data);
        let root = tempdir().unwrap();
        let store =
            Store::new(root.path(), root.path(), THRESHOLD, Duration::from_secs(60)).unwrap();
        store
            .reserve(&expected, PART + 1)
            .unwrap()
            .unwrap()
            .save(0, &data[..PART as usize])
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
            .body(source, expected, PART + 1, |_| {})
            .await
            .unwrap();
        assert_eq!(downloads.slots.available_permits(), GLOBAL - 1);
        assert_eq!(&body.collect().await.unwrap().to_bytes()[..], &data);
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
            .body(source.clone(), key(b"abc"), 3, |_| {})
            .await
            .unwrap();
        assert_eq!(body.collect().await.unwrap().to_bytes(), "abc");
        let body = downloads
            .body(source.clone(), key(b"bad"), 3, |_| {})
            .await
            .unwrap();
        assert!(body.collect().await.is_err());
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
            .body(source, key(b"abc"), 3, |_| {})
            .await
            .unwrap();
        assert!(body.collect().await.is_err());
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
            .body(source, key(b"abc"), 3, |_| {})
            .await
            .unwrap();
        assert!(body.collect().await.is_err());
    }

    #[tokio::test]
    async fn rejects_changed_size_and_short_body() {
        let mut req = HeaderMap::new();
        req.insert(RANGE, "bytes=0-2".parse().unwrap());
        for range in ["bytes 0-2/4", "bytes 0-2/3", "bytes 1-3/4"] {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_RANGE, range.parse().unwrap());
            headers.insert("content-length", "3".parse().unwrap());
            let stream = stream::iter([Ok::<_, io::Error>(Bytes::from_static(b"ab"))]);
            assert!(
                collect(StatusCode::PARTIAL_CONTENT, &req, &headers, stream, 3, 3)
                    .await
                    .is_err()
            );
        }
    }
}
