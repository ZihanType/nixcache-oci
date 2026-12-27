//! 只给本次验收的 Nix 子进程提供授权路径。这个回环服务没有生产索引、刷新或透传入口。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::Error,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
    serve,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::{NarDigest, NarInfo, StoreHash, backup::Saved, validate_store_path};
use nixcache_ghcr::{OciClient, ReqwestTransport};
use reqwest::{Client, redirect::Policy};
use ring::digest::{Context, SHA256};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::{fs::File, io::AsyncWriteExt, net::TcpListener, sync::OnceCell};
use tokio_util::io::ReaderStream;

use super::Result as SnapshotResult;
use crate::{
    backup::Backup,
    nix::official,
    receipt::{Submission, fingerprint, nix32, official_signature},
    round::VERIFY_CONCURRENCY,
    verification::{verify, verify_paths},
};

fn http() -> SnapshotResult<Client> {
    // 只连接官方来源，停滞 30 秒按临时读取失败处理。
    Ok(Client::builder()
        .redirect(Policy::none())
        .read_timeout(Duration::from_secs(30))
        .build()?)
}

pub(super) async fn official_archives(
    required: &BTreeSet<StoreHash>,
) -> SnapshotResult<BTreeMap<StoreHash, String>> {
    let client = &http()?;
    let base = &official::origin().ok_or("官方来源不可用")?;
    // 同收尾的八路并发，只查完整验收中有官方签名且不在私有索引的路径。
    let result = stream::iter(required)
        .map(|hash| async move {
            let info = official::fetch(client, base, hash)
                .await
                .ok_or("缺少官方归档")?;
            Ok::<_, &'static str>((hash.clone(), info.to_narinfo_string()))
        })
        .buffer_unordered(VERIFY_CONCURRENCY)
        .try_collect()
        .await?;
    Ok(result)
}

struct Cache {
    info: HashMap<String, String>,
    private: HashMap<String, NarDigest>,
    official: HashMap<String, NarInfo>,
    http: Client,
    oci: OciClient<ReqwestTransport>,
    bytes: AtomicU64,
    shared: HashMap<NarDigest, OnceCell<PathBuf>>,
    dir: TempDir,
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
        return official_body(cache.clone(), info).await;
    }
    let digest = cache.private.get(&name).ok_or(StatusCode::NOT_FOUND)?;
    // 只为跨平台或跨路径重复的归档保留压缩正文。校验流完整结束后才允许第二个读取方复用。
    if let Some(slot) = cache.shared.get(digest) {
        let path = slot
            .get_or_try_init(|| async {
                let path = cache.dir.path().join(digest.as_str());
                let mut file = File::create(&path)
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                let mut response = cache
                    .oci
                    .blobs()
                    .stream(digest.as_str())
                    .await
                    .map_err(|_| StatusCode::BAD_GATEWAY)?;
                if response.status != StatusCode::OK {
                    return Err(StatusCode::BAD_GATEWAY);
                }
                while let Some(bytes) = response
                    .stream
                    .try_next()
                    .await
                    .map_err(|_| StatusCode::BAD_GATEWAY)?
                {
                    file.write_all(&bytes)
                        .await
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    cache.bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                }
                file.flush()
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                Ok(path)
            })
            .await?;
        let file = File::open(path)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return Ok(Body::from_stream(ReaderStream::new(file)));
    }
    let response = cache
        .oci
        .blobs()
        .stream(digest.as_str())
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if response.status != StatusCode::OK {
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(Body::from_stream(response.stream.inspect_ok(move |b| {
        cache.bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
    })))
}

// 只按冻结的文件名获取正文。压缩表示由冻结的 FileHash 校验，原始内容另由 Nix 验签。
async fn official_body(cache: Arc<Cache>, info: &NarInfo) -> Result<Body, StatusCode> {
    let base = official::origin().ok_or(StatusCode::BAD_GATEWAY)?;
    let response = cache
        .http
        .get(format!("{base}/{}", info.url()))
        .send()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let size = info.file_size.ok_or(StatusCode::BAD_GATEWAY)?;
    let expected = nix32(info.file_hash.as_deref().ok_or(StatusCode::BAD_GATEWAY)?)
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if response.status() != StatusCode::OK || response.content_length().is_some_and(|n| n != size) {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let initial = (
        response.bytes_stream(),
        size,
        Context::new(&SHA256),
        expected,
        cache,
    );
    Ok(Body::from_stream(stream::try_unfold(
        initial,
        |(mut stream, remaining, mut sha, expected, cache)| async move {
            if let Some(bytes) = stream.try_next().await.map_err(Error::other)? {
                let n = bytes.len() as u64;
                let remaining = remaining
                    .checked_sub(n)
                    .ok_or_else(|| Error::other("官方归档超长"))?;
                sha.update(&bytes);
                cache.bytes.fetch_add(n, Ordering::Relaxed);
                Ok(Some((bytes, (stream, remaining, sha, expected, cache))))
            } else {
                let actual = nix32(&format!("sha256-{}", STANDARD.encode(sha.finish())))
                    .map_err(Error::other)?;
                if remaining != 0 || actual != expected {
                    return Err(Error::other("官方归档摘要或大小不符"));
                }
                Ok(None)
            }
        },
    )))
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
        shared: HashMap::new(),
        dir: tempdir()?,
        http: http()?,
        official: HashMap::new(),
    };
    for (hash, info) in official {
        let mut local = info.clone();
        // 官方与私有下载地址互斥，避免同名归档误转发。
        local.nar_basename = format!("official-{hash}.nar");
        cache
            .info
            .insert(format!("{hash}.narinfo"), local.to_narinfo_string());
        cache.official.insert(local.nar_basename.clone(), info);
    }
    Ok(cache)
}

async fn listen(cache: Cache) -> SnapshotResult<(TcpListener, String, Router, Arc<Cache>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let from = format!("http://{}", listener.local_addr()?);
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

/// 恢复元数据不依赖构建回执。把所有待开放路径视为验收目标，绝不回源替换缺失的私有归档。
pub(crate) async fn verify_recovery(
    backup: &Backup,
    cycles: &BTreeSet<StoreHash>,
    oci: OciClient<ReqwestTransport>,
) -> SnapshotResult<()> {
    let required = backup
        .paths
        .iter()
        .filter_map(|(hash, item)| matches!(item, Saved::Official { .. }).then_some(hash.clone()))
        .collect();
    let mut official = HashMap::new();
    let mut paths = Vec::new();
    let mut individual = Vec::new();
    let mut include = |hash: &StoreHash, path: String| {
        if cycles.contains(hash) {
            individual.push(path);
        } else {
            paths.push(path);
        }
    };
    for (hash, body) in official_archives(&required).await? {
        let info = NarInfo::parse(&body)?;
        let expected = fingerprint(
            &info.store_path,
            &info.nar_hash,
            info.nar_size,
            &info.references,
        )?;
        if official_signature(&expected, &info.signatures).is_none()
            || backup.paths[&hash].fingerprint(&hash, &backup.public_key) != Some(expected)
        {
            return Err("官方路径与已核实的签名不符".into());
        }
        include(&hash, info.store_path.clone());
        official.insert(hash, info);
    }
    let mut cache = create(official, oci)?;
    for (hash, item) in &backup.paths {
        if let Saved::Private { published, .. } = item {
            let entry = &published.entry;
            include(hash, entry.narinfo_meta.store_path.clone());
            cache
                .info
                .insert(format!("{hash}.narinfo"), entry.to_narinfo_string());
            cache
                .private
                .insert(entry.nar_basename().to_owned(), entry.nar_digest.clone());
        }
    }
    let (listener, from, router, _) = listen(cache).await?;
    tokio::select! {
        _ = serve(listener, router) => Err("恢复验收代理中断".into()),
        result = verify_paths(&paths, &individual, &from, &backup.public_key) => Ok(result?),
    }
}

pub(super) async fn recover(
    key: &str,
    submissions: &[Submission],
    full: bool,
    official: HashMap<StoreHash, NarInfo>,
    oci: OciClient<ReqwestTransport>,
    stats: &mut Value,
) -> SnapshotResult<()> {
    let mut cache = create(official, oci)?;
    let mut seen = HashSet::new();
    for submission in submissions {
        let capture = &submission.capture;
        for path in capture
            .probe
            .iter()
            .chain(capture.runtime.iter().filter(|_| full))
        {
            let hash = validate_store_path(path)?;
            let Some(stored) = capture.private.get(&hash) else {
                if !cache.info.contains_key(&format!("{hash}.narinfo")) {
                    return Err("缺少原始归档".into());
                }
                continue;
            };
            let entry = &stored.entry;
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
    let (listener, from, router, cache) = listen(cache).await?;
    let copy = async {
        let mut probe_ms = 0;
        let mut runtime_ms = 0;
        for submission in submissions {
            let start = Instant::now();
            verify(submission, &from, key, true).await?;
            probe_ms += start.elapsed().as_millis();
            if full && !submission.capture.roots.is_empty() {
                let start = Instant::now();
                verify(submission, &from, key, false).await?;
                runtime_ms += start.elapsed().as_millis();
            }
        }
        stats["probeMs"] = json!(probe_ms);
        stats["runtimeMs"] = json!(runtime_ms);
        stats["proxyBytes"] = json!(cache.bytes.load(Ordering::Relaxed));
        Ok(())
    };
    tokio::select! {
        _ = serve(listener, router) => Err("冻结验收代理中断".into()),
        result = copy => result,
    }
}
