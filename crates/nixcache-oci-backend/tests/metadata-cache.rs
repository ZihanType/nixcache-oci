// 从 OCI 读取接口验证跨进程副本、完整性回源及实时入口，避免只测试缓存文件本身。
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use bytes::Bytes;
use nixcache_core::NarArtifact;
use nixcache_oci::{
    CacheLayerMediaTypeV8, ContentDigest, NarDigest, OciClient, OciDescriptor, OciError,
    OciReadLimits, OciTransport, ShardDataPayload, TransportError, build_image_index,
};
use nixcache_oci_backend::ReqwestTransport;
use serde_json::{json, to_vec};
use tempfile::{NamedTempFile, tempdir};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path_regex},
};

fn client(server: &MockServer, directory: &Path, repo: &str) -> OciClient<ReqwestTransport> {
    OciClient::with_transport(
        &server.uri(),
        repo,
        "fixture-secret",
        false,
        ReqwestTransport::default().with_metadata_cache(directory),
        OciReadLimits::default(),
    )
    .unwrap()
}

fn descriptor(bytes: &[u8]) -> OciDescriptor {
    OciDescriptor {
        media_type: CacheLayerMediaTypeV8::SHARD_DATA_V8_ZSTD.into(),
        digest: ContentDigest::from_bytes(bytes).to_string(),
        size: bytes.len() as u64,
        platform: None,
        annotations: None,
    }
}

fn files(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return vec![];
    };
    entries
        .flat_map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

fn copy_tree(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target)
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

async fn serve_blob(server: &MockServer, bytes: &[u8]) {
    Mock::given(method("GET"))
        .and(path_regex(".*/blobs/.*"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
        .mount(server)
        .await;
}

#[tokio::test]
async fn immutable_metadata_survives_new_clients_and_artifact_directory_copy() {
    let server = MockServer::start().await;
    let original = tempdir().unwrap();
    let transferred = tempdir().unwrap();
    let bytes = b"only verified index metadata";
    serve_blob(&server, bytes).await;
    let object = descriptor(bytes);
    let first = client(&server, original.path(), "test/cache");
    assert_eq!(
        first
            .blobs()
            .get_metadata_descriptor(&object)
            .await
            .unwrap(),
        bytes.as_slice()
    );
    assert_eq!(first.transport().metadata_cache_stats().unwrap().misses, 1);
    copy_tree(original.path(), transferred.path());
    let next = client(&server, transferred.path(), "test/cache");
    assert_eq!(
        next.blobs().get_metadata_descriptor(&object).await.unwrap(),
        bytes.as_slice()
    );
    let stats = next.transport().metadata_cache_stats().unwrap();
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.get_requests, 0);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    // 目录只包含原始元数据，不保存请求头、令牌或副本来源地址。
    for path in files(transferred.path()) {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    let another_repo = client(&server, transferred.path(), "other/cache");
    another_repo
        .blobs()
        .get_metadata_descriptor(&object)
        .await
        .unwrap();
    assert_eq!(
        another_repo
            .transport()
            .metadata_cache_stats()
            .unwrap()
            .misses,
        1
    );
    let another_registry = MockServer::start().await;
    serve_blob(&another_registry, bytes).await;
    client(&another_registry, transferred.path(), "test/cache")
        .blobs()
        .get_metadata_descriptor(&object)
        .await
        .unwrap();
    assert_eq!(another_registry.received_requests().await.unwrap().len(), 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn corrupt_or_wrong_sized_cache_refetches_and_repairs_the_file() {
    let server = MockServer::start().await;
    let directory = tempdir().unwrap();
    let bytes = b"authentic metadata";
    serve_blob(&server, bytes).await;
    let object = descriptor(bytes);
    client(&server, directory.path(), "test/cache")
        .blobs()
        .get_metadata_descriptor(&object)
        .await
        .unwrap();
    let file = files(directory.path()).pop().unwrap();
    for replacement in [
        b"bad".to_vec(),
        vec![b'x'; bytes.len()],
        vec![b'x'; bytes.len() + 1],
    ] {
        fs::write(&file, replacement).unwrap();
        let next = client(&server, directory.path(), "test/cache");
        assert_eq!(
            next.blobs().get_metadata_descriptor(&object).await.unwrap(),
            bytes.as_slice()
        );
        let stats = next.transport().metadata_cache_stats().unwrap();
        assert_eq!(stats.invalid, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.get_requests, 1);
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn nar_payloads_are_never_added_to_metadata_cache() {
    let server = MockServer::start().await;
    let directory = tempdir().unwrap();
    let bytes = b"fixture NAR bytes";
    serve_blob(&server, bytes).await;
    let mut object = descriptor(bytes);
    object.media_type = "application/vnd.nixcache.nar.v1".into();
    let oci = client(&server, directory.path(), "test/cache");
    for _ in 0..2 {
        assert_eq!(
            oci.blobs().get_metadata_descriptor(&object).await.unwrap(),
            bytes.as_slice()
        );
    }
    assert!(files(directory.path()).is_empty());
    assert_eq!(
        oci.transport().metadata_cache_stats().unwrap().get_requests,
        2
    );
}

#[tokio::test]
async fn mutable_entry_is_fresh_and_digest_reads_can_reuse_cached_manifests() {
    let server = MockServer::start().await;
    let directory = tempdir().unwrap();
    let first = to_vec(&build_image_index(vec![], "first")).unwrap();
    let second = to_vec(&build_image_index(vec![], "second")).unwrap();
    let first_digest = ContentDigest::from_bytes(&first).to_string();
    let changed = Arc::new(AtomicBool::new(false));
    let selected = changed.clone();
    let old = first.clone();
    let new = second.clone();
    Mock::given(method("GET"))
        .and(path_regex(".*/manifests/cache-index"))
        .respond_with(move |_: &Request| {
            let body = if selected.load(Ordering::SeqCst) {
                new.clone()
            } else {
                old.clone()
            };
            ResponseTemplate::new(200).set_body_bytes(body)
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(".*/manifests/sha256:.*"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(first.clone()))
        .mount(&server)
        .await;
    let old_client = client(&server, directory.path(), "test/cache");
    let old_index = old_client
        .manifests()
        .fetch_artifact("cache-index")
        .await
        .unwrap()
        .unwrap();
    changed.store(true, Ordering::SeqCst);
    let current = client(&server, directory.path(), "test/cache");
    let new_index = current
        .manifests()
        .fetch_artifact("cache-index")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        new_index.digest, old_index.digest,
        "可变入口不能从旧副本返回"
    );
    assert_eq!(
        current
            .manifests()
            .fetch_artifact(&first_digest)
            .await
            .unwrap()
            .unwrap()
            .digest,
        first_digest
    );
    assert_eq!(current.transport().metadata_cache_stats().unwrap().hits, 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert!(
        current
            .manifests()
            .get_with_digest_and_size(&first_digest, first.len() as u64 + 1)
            .await
            .is_err(),
        "本地命中也不能绕过描述符大小校验"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn successful_metadata_writes_warm_the_next_process_but_failed_writes_do_not() {
    let server = MockServer::start().await;
    let directory = tempdir().unwrap();
    Mock::given(method("HEAD"))
        .and(path_regex(".*/blobs/.*"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path_regex(".*/manifests/cache-index"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;
    let oci = client(&server, directory.path(), "test/cache");
    let data = ShardDataPayload::new(0).unwrap();
    let (digest, size, _) = oci.blobs().push_zstd_metadata(&data).await.unwrap();
    let mut object = descriptor(b"");
    object.digest = digest.to_string();
    object.size = size;
    let manifest = to_vec(&build_image_index(vec![], "uploaded")).unwrap();
    let manifest_text = String::from_utf8(manifest.clone()).unwrap();
    oci.manifests()
        .put("cache-index", &manifest_text)
        .await
        .unwrap();
    let next = client(&server, directory.path(), "test/cache");
    assert_eq!(
        ContentDigest::from_bytes(&next.blobs().get_metadata_descriptor(&object).await.unwrap()),
        digest
    );
    next.manifests()
        .fetch_artifact(ContentDigest::from_bytes(&manifest).as_str())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.transport().metadata_cache_stats().unwrap().hits, 2);
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method.as_str() != "GET")
    );
    let before = files(directory.path()).len();
    assert!(
        oci.manifests()
            .put(
                "failure",
                &String::from_utf8(to_vec(&build_image_index(vec![], "failed")).unwrap()).unwrap()
            )
            .await
            .is_err()
    );
    assert_eq!(files(directory.path()).len(), before);
}

#[tokio::test]
async fn unavailable_cache_directory_does_not_fail_authoritative_reads() {
    let server = MockServer::start().await;
    let blocked = NamedTempFile::new().unwrap();
    let bytes = b"metadata with unavailable cache";
    serve_blob(&server, bytes).await;
    let oci = client(&server, blocked.path(), "test/cache");
    assert_eq!(
        oci.blobs()
            .get_metadata_descriptor(&descriptor(bytes))
            .await
            .unwrap(),
        bytes.as_slice()
    );
    let stats = oci.transport().metadata_cache_stats().unwrap();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.write_errors, 1);
}

// 复现 GC 读取 GHCR 分片时在收到 HTTP 响应头之前断连。若客户端继续请求，
// 在指定次数后返回完整分片，便于区分成功恢复、提前退出和超过重试上限。
async fn disconnecting_client(
    transport: ReqwestTransport,
    failures: usize,
    body: &'static [u8],
) -> OciClient<ReqwestTransport> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        for attempt in 0..=failures {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
            }
            if attempt == failures {
                let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                socket.write_all(headers.as_bytes()).await.unwrap();
                socket.write_all(body).await.unwrap();
            }
        }
    });
    OciClient::with_transport(
        &registry,
        "test/cache",
        "",
        false,
        transport,
        OciReadLimits::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn shard_disconnect_retries_only_the_failed_read_and_caches_verified_bytes() {
    let bytes = b"retried metadata";
    let directory = tempdir().unwrap();
    let transport = ReqwestTransport::default().with_metadata_cache(directory.path());
    let oci = disconnecting_client(transport, 1, bytes).await;
    let object = descriptor(bytes);
    for _ in 0..2 {
        assert_eq!(
            oci.blobs().get_metadata_descriptor(&object).await.unwrap(),
            bytes.as_slice()
        );
    }
    let stats = oci.transport().metadata_cache_stats().unwrap();
    assert_eq!(stats.get_requests, 2);
    assert_eq!(stats.retries, 1);
    assert_eq!(stats.retry_wait_millis, 250);
    assert_eq!(stats.hits, 1);
}

#[tokio::test]
async fn persistent_disconnects_stop_after_three_gets_even_with_inventory_retries() {
    let bytes = b"must not be reached";
    // 第四次请求能成功，且统计预算也允许发出，只有正确的重试上限才能阻止它。
    for transport in [
        ReqwestTransport::default(),
        ReqwestTransport::inventory(4).unwrap(),
    ] {
        let directory = tempdir().unwrap();
        let transport = transport.with_metadata_cache(directory.path());
        let oci = disconnecting_client(transport, 3, bytes).await;
        let result = oci
            .blobs()
            .get_metadata_descriptor(&descriptor(bytes))
            .await;
        assert!(matches!(
            result,
            Err(OciError::Transport(TransportError::ConnectionFailed { .. }))
        ));
        let stats = oci.transport().metadata_cache_stats().unwrap();
        assert_eq!(stats.stored, 0);
        if let Some(remaining) = oci.transport().remaining_requests() {
            assert_eq!(remaining, 1);
        } else {
            assert_eq!(stats.get_requests, 3);
            assert_eq!(stats.retries, 2);
            assert_eq!(stats.retry_wait_millis, 750);
        }
    }
}

#[tokio::test]
async fn transient_failures_are_counted_and_only_successful_bodies_are_cached() {
    let server = MockServer::start().await;
    let directory = tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let bytes = Bytes::from_static(b"eventually available metadata");
    let body = bytes.clone();
    Mock::given(method("GET"))
        .and(path_regex(".*/blobs/.*"))
        .respond_with(move |_: &Request| {
            if observed.fetch_add(1, Ordering::SeqCst) < 2 {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200).set_body_bytes(body.to_vec())
            }
        })
        .mount(&server)
        .await;
    let oci = client(&server, directory.path(), "test/cache");
    let object = descriptor(&bytes);
    assert_eq!(
        oci.blobs().get_metadata_descriptor(&object).await.unwrap(),
        bytes
    );
    let stats = oci.transport().metadata_cache_stats().unwrap();
    assert_eq!(stats.get_requests, 3);
    assert_eq!(stats.retries, 2);
    assert_eq!(stats.retry_wait_millis, 750);
    assert_eq!(stats.requested_wait_millis, 750);
    assert_eq!(
        oci.blobs().get_metadata_descriptor(&object).await.unwrap(),
        bytes
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

// 已缓存的清单不能把已删除版本误判为仍存在，删除后的确认必须访问远端。
#[tokio::test]
async fn reclamation_checks_remote_absence_even_when_manifest_is_cached() {
    let server = MockServer::start().await;
    let directory = tempdir().unwrap();
    let deleted = Arc::new(AtomicBool::new(false));
    let stays_present = Arc::new(AtomicBool::new(false));
    let nar = NarDigest::new_sha256(&"a".repeat(64)).unwrap();
    let body = to_vec(&json!({
        "schemaVersion":2,
        "mediaType":"application/vnd.oci.image.manifest.v1+json",
        "config":{
            "mediaType":"application/vnd.oci.image.config.v1+json",
            "digest":ContentDigest::from_bytes(b"{}").to_string(),
            "size":2
        },
        "layers":[{"mediaType":"application/vnd.nixcache.nar.v1","digest":nar.as_str(),"size":42}],
        "annotations":{"org.nixos.nixcache.managed":"nar-v1"}
    }))
    .unwrap();
    let manifest_digest = ContentDigest::from_bytes(&body).to_string();
    let observed = deleted.clone();
    let retained = stays_present.clone();
    Mock::given(method("GET"))
        .and(path_regex(".*/manifests/.*"))
        .respond_with(move |_: &Request| {
            if observed.load(Ordering::Relaxed) && !retained.load(Ordering::Relaxed) {
                ResponseTemplate::new(404)
            } else {
                ResponseTemplate::new(200).set_body_bytes(body.clone())
            }
        })
        .mount(&server)
        .await;
    let observed = deleted.clone();
    Mock::given(method("DELETE"))
        .respond_with(move |_: &Request| {
            observed.store(true, Ordering::Relaxed);
            ResponseTemplate::new(202)
        })
        .mount(&server)
        .await;
    let observed = deleted.clone();
    Mock::given(method("HEAD"))
        .respond_with(move |_: &Request| {
            let status = if observed.load(Ordering::Relaxed) {
                404
            } else {
                200
            };
            ResponseTemplate::new(status)
        })
        .mount(&server)
        .await;
    let oci = client(&server, directory.path(), "test/cache");
    oci.manifests()
        .fetch_artifact(&manifest_digest)
        .await
        .unwrap()
        .unwrap();
    let report = oci
        .retention()
        .reclaim_nars(
            &BTreeMap::from([(
                nar.clone(),
                NarArtifact {
                    manifest_digest: manifest_digest.clone(),
                    compressed_size: 42,
                },
            )]),
            &HashSet::new(),
            1,
        )
        .await
        .unwrap();
    assert!(report.deleted.contains(&nar));
    assert!(deleted.load(Ordering::Relaxed));
    assert_eq!(oci.transport().metadata_cache_stats().unwrap().hits, 1);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method.as_str() == "GET")
            .count(),
        2
    );
    assert_eq!(requests.last().unwrap().method.as_str(), "GET");
    // 即使 DELETE 被接受，只要实时 GET 仍返回清单，就必须报错而非确认删除。
    stays_present.store(true, Ordering::Relaxed);
    let error = oci
        .retention()
        .reclaim_nars(
            &BTreeMap::from([(
                nar,
                NarArtifact {
                    manifest_digest,
                    compressed_size: 42,
                },
            )]),
            &HashSet::new(),
            1,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("still exists after deletion"));
}
