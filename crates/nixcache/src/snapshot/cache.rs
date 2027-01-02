//! 只给本次验收的 Nix 子进程提供授权路径。这个回环服务没有生产索引、刷新或透传入口。
use crate::workflow::workflow_error;
use error2::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt, io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use super::{Stats, WorkflowError};
use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
    serve,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use nixcache_core::{
    NarDigest, NarInfo, NarInfoMeta, PublicKey, StoreHash, error::core_error, signature::nix32,
    widen,
};
use nixcache_ghcr::{ContentDigest, OciClient, OciError, ReqwestTransport, error::oci_error};
use reqwest::{Client, redirect::Policy};
use ring::digest::{Context, SHA256};
use tempfile::{TempDir, tempdir};
use tokio::{fs::File, io::AsyncWriteExt, net::TcpListener, sync::OnceCell};
use tokio_util::io::ReaderStream;

use super::{Result as SnapshotResult, checks::DownloadFailure};
use crate::{nix::official, round::VERIFY_CONCURRENCY, verification::verify};

fn http() -> SnapshotResult<Client> {
    // 只连接官方来源，停滞 30 秒按临时读取失败处理。
    Client::builder()
        .redirect(Policy::none())
        .read_timeout(Duration::from_secs(30))
        .build()
        .map_err(reqwest::Error::without_url)
        .context(workflow_error::Official2)
}

pub(crate) async fn official_archives(
    required: &BTreeSet<StoreHash>,
) -> SnapshotResult<BTreeMap<StoreHash, String>> {
    let client = &http().attach()?;
    let base = &official::origin().context(workflow_error::OfficialOrigin2)?;
    // 同收尾的八路并发，只查完整验收中有官方签名且不在私有索引的路径。
    fetch_archives(client, base, required).await.attach()
}

#[derive(Debug)]
pub struct LookupFailures(BTreeMap<StoreHash, official::LookupError>);

impl fmt::Display for LookupFailures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (hash, error) in &self.0 {
            writeln!(
                f,
                "核对官方归档 {hash} 失败，{}",
                error.backtrace().error_message()
            )?;
        }
        Ok(())
    }
}

async fn fetch_archives(
    client: &Client,
    base: &str,
    required: &BTreeSet<StoreHash>,
) -> SnapshotResult<BTreeMap<StoreHash, String>> {
    let mut reads = stream::iter(required)
        .map(|hash| async move { (hash, official::lookup(client, base, hash).await.attach()) })
        .buffer_unordered(VERIFY_CONCURRENCY);
    let mut result = BTreeMap::new();
    let mut failures = BTreeMap::new();
    while let Some((hash, read)) = reads.next().await {
        match read {
            Ok(info) => {
                result.insert(hash.clone(), info.to_narinfo_string());
            }
            Err(error) => {
                failures.insert(hash.clone(), error);
            }
        }
    }
    if !failures.is_empty() {
        return Err(LookupFailures(failures).context(workflow_error::OfficialArchive2));
    }
    Ok(result)
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
enum RecoveryError {
    #[error2(display("验收代理转发的字节总数溢出"))]
    ProxyBytes { backtrace: Backtrace },
    #[error2(display("官方归档 {path} 下载失败，{source}"))]
    Official {
        path: String,
        source: Arc<OfficialBodyError>,
        backtrace: Backtrace,
    },
    #[error2(display("共享归档 {digest} 本地读写失败，{source}"))]
    File {
        digest: NarDigest,
        source: Arc<io::Error>,
        backtrace: Backtrace,
    },
}

/// 验收代理不能把错误细节交给 HTTP 调用方。连同引发的恢复失败一起交付加密诊断。
#[derive(Debug)]
pub struct RecoveryFailures {
    failures: Vec<RecoveryError>,
    source: Box<WorkflowError>,
}

impl fmt::Display for RecoveryFailures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "从空缓存恢复失败，{}",
            self.source.backtrace().error_message()
        )?;
        for cause in &self.failures {
            writeln!(f, "{}", cause.backtrace().error_message())?;
        }
        Ok(())
    }
}

struct Cache {
    info: HashMap<String, String>,
    private: HashMap<String, NarDigest>,
    official: HashMap<String, NarInfo>,
    http: Client,
    oci: OciClient<ReqwestTransport>,
    bytes: AtomicU64,
    overflow: AtomicBool,
    failures: Mutex<Vec<(NarDigest, DownloadFailure)>>,
    recovery: Mutex<Vec<RecoveryError>>,
    shared: HashMap<NarDigest, OnceCell<PathBuf>>,
    dir: TempDir,
}

impl Cache {
    fn record_bytes(&self, amount: u64) {
        if self
            .bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(amount)
            })
            .is_err()
        {
            self.overflow.store(true, Ordering::Relaxed);
        }
    }

    fn file_error(&self, digest: &NarDigest, error: io::Error) -> Arc<io::Error> {
        let source = Arc::new(error);
        self.recovery
            .lock()
            .expect("验收诊断锁")
            .push(source.clone().context(recovery_error::File2 {
                digest: digest.clone(),
            }));
        source
    }

    fn official_error(&self, path: String, error: OfficialBodyError) -> Arc<OfficialBodyError> {
        let source = Arc::new(error);
        self.recovery
            .lock()
            .expect("验收诊断锁")
            .push(source.clone().context(recovery_error::Official2 { path }));
        source
    }

    fn failed(&self, digest: &NarDigest, error: &OciError) -> StatusCode {
        self.failures
            .lock()
            .expect("归档诊断锁")
            .push((digest.clone(), DownloadFailure::proxy(error)));
        StatusCode::BAD_GATEWAY
    }
}

// 复制探针和恢复闭包时，Nix 只能看到代理的响应。保留来自 GHCR 的真实故障类别。
async fn private_body(
    cache: Arc<Cache>,
    digest: NarDigest,
) -> Result<impl Stream<Item = Result<Bytes, OciError>>, StatusCode> {
    let response = cache
        .oci
        .blobs()
        .stream(&ContentDigest::from(&digest))
        .await
        .map_err(|e| cache.failed(&digest, &e))?;
    if response.status() != StatusCode::OK {
        return Err(cache.failed(
            &digest,
            &oci_error::BlobDownloadFailed2 {
                status: response.status(),
            }
            .build(),
        ));
    }
    Ok(response.into_stream().inspect(move |part| match part {
        Ok(chunk) => {
            cache.record_bytes(widen(chunk.len()));
        }
        Err(error) => {
            cache.failed(&digest, error);
        }
    }))
}

async fn narinfo(
    State(cache): State<Arc<Cache>>,
    Path(name): Path<String>,
) -> Result<String, StatusCode> {
    cache.info.get(&name).cloned().ok_or(StatusCode::NOT_FOUND)
}

async fn archive(
    State(cache): State<Arc<Cache>>,
    Path(name): Path<String>,
) -> Result<Body, StatusCode> {
    if let Some(info) = cache.official.get(&name) {
        return official_body(cache.clone(), info).await.map_err(|error| {
            cache.official_error(info.store_path.to_string(), error);
            StatusCode::BAD_GATEWAY
        });
    }
    let digest = cache.private.get(&name).ok_or(StatusCode::NOT_FOUND)?;
    // 只为跨平台或跨路径重复的归档保留压缩正文。校验流完整结束后才允许第二个读取方复用。
    if let Some(slot) = cache.shared.get(digest) {
        let file_error = |error| {
            cache.file_error(digest, error);
            StatusCode::INTERNAL_SERVER_ERROR
        };
        let path = slot
            .get_or_try_init(|| async {
                let path = cache.dir.path().join(digest.as_str());
                let mut file = File::create(&path).await.map_err(file_error)?;
                let mut body = private_body(cache.clone(), digest.clone()).await?;
                while let Some(bytes) =
                    body.try_next().await.map_err(|_| StatusCode::BAD_GATEWAY)?
                {
                    file.write_all(&bytes).await.map_err(file_error)?;
                }
                file.flush().await.map_err(file_error)?;
                Ok::<_, StatusCode>(path)
            })
            .await?;
        let file = File::open(path).await.map_err(file_error)?;
        let digest = digest.clone();
        return Ok(Body::from_stream(
            ReaderStream::new(file).map_err(move |error| cache.file_error(&digest, error)),
        ));
    }
    Ok(Body::from_stream(
        private_body(cache.clone(), digest.clone()).await?,
    ))
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
enum OfficialBodyError {
    #[error2(display("官方归档实际长度超出范围"))]
    Overflow { backtrace: Backtrace },
    #[error2(display("官方归档来源不可用"))]
    Origin { backtrace: Backtrace },
    #[error2(display("请求官方归档失败"))]
    Request {
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("官方归档缺少大小"))]
    MissingSize { backtrace: Backtrace },
    #[error2(display("官方归档缺少文件摘要"))]
    MissingDigest { backtrace: Backtrace },
    #[error2(display("官方归档响应状态异常，收到 {status}"))]
    Status {
        status: StatusCode,
        backtrace: Backtrace,
    },
    #[error2(display("官方归档声明的大小不符，预期 {expected} 字节，实际 {actual} 字节"))]
    ContentLength {
        expected: u64,
        actual: u64,
        backtrace: Backtrace,
    },
    #[error2(display("读取官方归档正文失败"))]
    Read {
        source: reqwest::Error,
        backtrace: Backtrace,
    },
    #[error2(display("官方归档过长，预期 {expected} 字节，已收到 {actual} 字节"))]
    Long {
        expected: u64,
        actual: u64,
        backtrace: Backtrace,
    },
    #[error2(display("官方归档过短，预期 {expected} 字节，收到 {actual} 字节"))]
    Short {
        expected: u64,
        actual: u64,
        backtrace: Backtrace,
    },
    #[error2(display("编码官方归档摘要失败"))]
    DigestEncoding { backtrace: Backtrace },
    #[error2(display("官方归档摘要不符，预期 {expected}，实际 {actual}"))]
    DigestMismatch {
        expected: String,
        actual: String,
        backtrace: Backtrace,
    },
}

// 只按冻结的文件名获取正文。压缩表示由冻结的 FileHash 校验，原始内容另由 Nix 验签。
async fn official_body(cache: Arc<Cache>, info: &NarInfo) -> Result<Body, OfficialBodyError> {
    let base = official::origin().context(official_body_error::Origin2)?;
    let size = info
        .file_size
        .context(official_body_error::MissingSize2)?
        .get();
    let expected = info
        .file_hash
        .as_ref()
        .context(official_body_error::MissingDigest2)?
        .nix32()
        .to_owned();
    let response = cache
        .http
        .get(format!("{base}/{}", info.url()))
        .send()
        .await
        .map_err(|error| error.without_url().context(official_body_error::Request2))?;
    if response.status() != StatusCode::OK {
        return official_body_error::Status2 {
            status: response.status(),
        }
        .fail();
    }
    if let Some(actual) = response.content_length()
        && actual != size
    {
        return official_body_error::ContentLength2 {
            expected: size,
            actual,
        }
        .fail();
    }
    let recovery = cache.clone();
    let path = info.store_path.to_string();
    Ok(Body::from_stream(
        official_stream(response.bytes_stream(), size, expected, move |n| {
            cache.record_bytes(n);
        })
        .map_err(move |error| recovery.official_error(path.clone(), error)),
    ))
}

fn official_stream(
    stream: impl Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
    size: u64,
    expected: String,
    progress: impl Fn(u64),
) -> impl Stream<Item = Result<Bytes, OfficialBodyError>> {
    let initial = (stream, 0u64, Context::new(&SHA256), expected, progress);
    stream::try_unfold(
        initial,
        move |(mut stream, received, mut sha, expected, progress)| async move {
            if let Some(bytes) = stream
                .try_next()
                .await
                .map_err(|error| error.without_url().context(official_body_error::Read2))?
            {
                let n = widen(bytes.len());
                let next = received
                    .checked_add(n)
                    .context(official_body_error::Overflow2)?;
                if next > size {
                    return official_body_error::Long2 {
                        expected: size,
                        actual: next,
                    }
                    .fail();
                }
                sha.update(&bytes);
                progress(n);
                Ok(Some((bytes, (stream, next, sha, expected, progress))))
            } else {
                if received != size {
                    return official_body_error::Short2 {
                        expected: size,
                        actual: received,
                    }
                    .fail();
                }
                let actual = nix32(&format!("sha256-{}", STANDARD.encode(sha.finish())))
                    .context(official_body_error::DigestEncoding2)?;
                if actual != expected {
                    return official_body_error::DigestMismatch2 { expected, actual }.fail();
                }
                Ok(None)
            }
        },
    )
}

fn create(
    official: HashMap<StoreHash, NarInfo>,
    oci: OciClient<ReqwestTransport>,
) -> SnapshotResult<Cache> {
    let mut cache = Cache {
        info: HashMap::new(),
        private: HashMap::new(),
        oci,
        bytes: AtomicU64::default(),
        overflow: AtomicBool::default(),
        failures: Mutex::default(),
        recovery: Mutex::default(),
        shared: HashMap::new(),
        dir: tempdir().context(workflow_error::Io2)?,
        http: http().attach()?,
        official: HashMap::new(),
    };
    for (hash, info) in official {
        let mut fields = (*info.meta).clone();
        // 官方与私有下载地址互斥，避免同名归档误转发。
        fields.nar_basename = format!("official-{hash}.nar")
            .parse()
            .context(core_error::Type2)
            .context(workflow_error::Core2)?;
        let local = NarInfoMeta::try_from(fields).context(workflow_error::Core2)?;
        cache
            .info
            .insert(format!("{hash}.narinfo"), local.render(info.nar_size));
        cache.official.insert(local.nar_basename.to_string(), info);
    }
    Ok(cache)
}

async fn listen(cache: Cache) -> SnapshotResult<(TcpListener, String, Router, Arc<Cache>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context(workflow_error::Io2)?;
    let from = format!(
        "http://{}",
        listener.local_addr().context(workflow_error::Io2)?
    );
    let cache = Arc::new(cache);
    let router = Router::new()
        .route(
            "/nix-cache-info",
            get(|| async { "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n" }),
        )
        .route("/{name}", get(narinfo))
        .route("/nar/{name}", get(archive))
        .with_state(cache.clone());
    Ok((listener, from, router, cache))
}

pub(super) async fn recover(
    key: &PublicKey,
    acceptance: &super::Acceptance,
    full: bool,
    official: HashMap<StoreHash, NarInfo>,
    oci: OciClient<ReqwestTransport>,
    stats: &mut Stats,
    mut failed: impl FnMut(&NarDigest, DownloadFailure),
) -> SnapshotResult<()> {
    let submissions = &acceptance.submissions;
    let mut cache = create(official, oci).attach()?;
    let mut seen = HashSet::new();
    for submission in submissions {
        let capture = &submission.capture;
        for path in capture
            .probe
            .iter()
            .chain(capture.runtime.iter().filter(|_| full))
        {
            let hash = path.hash().clone();
            let Some(entry) = acceptance.prepared.selected().get(&hash) else {
                if !cache.info.contains_key(&format!("{hash}.narinfo")) {
                    return workflow_error::MissingArchive2.fail();
                }
                continue;
            };
            if !seen.insert(entry.nar_digest.clone()) {
                cache.shared.entry(entry.nar_digest.clone()).or_default();
            }
            cache
                .info
                .insert(format!("{hash}.narinfo"), entry.to_narinfo_string());
            cache
                .private
                .insert(entry.nar_basename().to_owned(), entry.nar_digest.clone());
        }
    }
    let (listener, from, router, cache) = listen(cache).await.attach()?;
    let copy = async {
        let mut probe_ms = 0u128;
        let mut runtime_ms = 0u128;
        for submission in submissions {
            let start = Instant::now();
            verify(submission, &from, key, true)
                .await
                .context(workflow_error::Builder2)?;
            probe_ms = probe_ms
                .checked_add(start.elapsed().as_millis())
                .context(workflow_error::StatisticsOverflow2)?;
            if full && !submission.capture.roots.is_empty() {
                let start = Instant::now();
                verify(submission, &from, key, false)
                    .await
                    .context(workflow_error::Builder2)?;
                runtime_ms = runtime_ms
                    .checked_add(start.elapsed().as_millis())
                    .context(workflow_error::StatisticsOverflow2)?;
            }
        }
        stats.timing.probe_ms = probe_ms;
        stats.timing.runtime_ms = runtime_ms;
        Ok(())
    };
    let result = tokio::select! {
        _ = serve(listener, router) => workflow_error::Interrupted2.fail(),
        result = copy => result,
    };
    let result = if cache.overflow.load(Ordering::Relaxed) {
        if result.is_err() {
            cache
                .recovery
                .lock()
                .expect("验收诊断锁")
                .push(recovery_error::ProxyBytes2.build());
        }
        result
            .and(workflow_error::StatisticsOverflow2.fail())
            .attach()
    } else {
        stats.timing.proxy_bytes = cache.bytes.load(Ordering::Relaxed);
        result
    };
    if let Err(source) = result {
        for (digest, failure) in cache.failures.lock().expect("归档诊断锁").drain(..) {
            failed(&digest, failure);
        }
        let failures = cache
            .recovery
            .lock()
            .expect("验收诊断锁")
            .drain(..)
            .collect::<Vec<_>>();
        if failures.is_empty() {
            return Err(source);
        }
        return Err(RecoveryFailures {
            failures,
            source: Box::new(source),
        }
        .context(workflow_error::Recovery2));
    }
    Ok(())
}

impl std::error::Error for LookupFailures {}

impl std::error::Error for RecoveryFailures {
    /// `None` 表示没有下层来源，这是标准 Error 接口的约定，此处始终返回实际来源。
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn official_reads_report_all_paths_and_lookup_errors() {
        use official::LookupError;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let hashes = BTreeSet::from([
            StoreHash::parse(&"1".repeat(32)).unwrap(),
            StoreHash::parse(&"2".repeat(32)).unwrap(),
        ]);
        let result = fetch_archives(&http().unwrap(), &server.uri(), &hashes).await;
        let Err(WorkflowError::OfficialArchive {
            source: failures, ..
        }) = result
        else {
            panic!("应保留官方查询失败");
        };
        assert!(failures.0.keys().eq(hashes.iter()));
        for (hash, error) in &failures.0 {
            assert!(matches!(
                error,
                LookupError::Http {
                    status: StatusCode::FORBIDDEN,
                    ..
                }
            ));
            assert!(failures.to_string().contains(hash.as_str()));
        }
    }

    #[tokio::test]
    async fn official_body_distinguishes_size_and_digest_errors() {
        let check = |size| {
            let data = stream::iter([Ok(Bytes::from_static(b"abc"))]);
            let expected = nix32(&format!("sha256-{}", STANDARD.encode([0; 32]))).unwrap();
            official_stream(data, size, expected, |_| {}).try_collect::<Vec<_>>()
        };
        assert!(matches!(
            check(4).await,
            Err(OfficialBodyError::Short {
                expected: 4,
                actual: 3,
                ..
            })
        ));
        assert!(matches!(
            check(2).await,
            Err(OfficialBodyError::Long {
                expected: 2,
                actual: 3,
                ..
            })
        ));
        assert!(matches!(
            check(3).await,
            Err(OfficialBodyError::DigestMismatch { .. })
        ));
    }
}
