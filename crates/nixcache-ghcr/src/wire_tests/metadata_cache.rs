// 从 OCI 读取接口验证跨进程副本、完整性回源及实时入口，避免只测试缓存文件本身。
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use bytes::Bytes;
use nixcache_core::widen;
use serde_json::to_vec;
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path_regex},
};

use crate::{
    CacheLayerMediaType, ContentDigest, DescriptorMediaType as Media, OciClient, OciDescriptor,
    OciError, OciReadLimits, OciTag, OciTransport, RegistryCredentials, ReqwestTransport,
    TransportError, build_image_index,
};

fn client(server: &MockServer, directory: &Path, repo: &str) -> OciClient<ReqwestTransport> {
    OciClient::with_transport(
        &server.uri(),
        &repo.parse().unwrap(),
        RegistryCredentials::new("fixture-secret").unwrap(),
        false,
        ReqwestTransport::default().with_metadata_cache(directory),
        OciReadLimits::default(),
    )
    .unwrap()
}

fn descriptor(bytes: &[u8]) -> OciDescriptor {
    OciDescriptor {
        media_type: Media::Nar,
        digest: ContentDigest::from_bytes(bytes),
        size: widen(bytes.len()),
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
    Mock::given(method("HEAD"))
        .and(path_regex(".*/blobs/.*"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("Content-Length", bytes.len().to_string()),
        )
        .mount(&server)
        .await;
    serve_blob(&server, bytes).await;
    let mut object = descriptor(bytes);
    object.media_type = Media::Cache(CacheLayerMediaType::ShardDataV10Zstd);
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
    assert_eq!(stats.head_requests, 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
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
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    server.reset().await;
    // 本机能校验通过的副本不能证明当前远端仍提供该层。
    assert!(matches!(
        next.blobs().get_metadata_descriptor(&object).await,
        Err(OciError::BlobNotFound { .. })
    ));
}

#[tokio::test]
async fn corrupt_or_wrong_sized_cache_refetches_and_repairs_the_file() {
    let server = MockServer::start().await;
    let directory = tempdir().unwrap();
    let bytes = b"authentic metadata";
    serve_blob(&server, bytes).await;
    let mut object = descriptor(bytes);
    object.media_type = Media::Cache(CacheLayerMediaType::ShardDataV10Zstd);
    client(&server, directory.path(), "test/cache")
        .blobs()
        .get_metadata_descriptor(&object)
        .await
        .unwrap();
    let file = files(directory.path()).pop().unwrap();
    for replacement in [
        b"bad".to_vec(),
        vec![b'x'; bytes.len()],
        vec![b'x'; bytes.len().checked_add(1).unwrap()],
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
    let object = descriptor(bytes);
    let oci = client(&server, directory.path(), "test/cache");
    for _ in 0..2 {
        assert_eq!(
            oci.blobs().get_descriptor(&object).await.unwrap(),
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
    let first = to_vec(&build_image_index(vec![], "first").unwrap()).unwrap();
    let second = to_vec(&build_image_index(vec![], "second").unwrap()).unwrap();
    let first_digest = ContentDigest::from_bytes(&first);
    let changed = Arc::new(AtomicBool::new(false));
    let selected = changed.clone();
    let old = first.clone();
    let new = second.clone();
    Mock::given(method("GET"))
        .and(path_regex(".*/manifests/fixture-manifest"))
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
    Mock::given(method("HEAD"))
        .and(path_regex(".*/manifests/sha256:.*"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("Content-Length", first.len().to_string()),
        )
        .mount(&server)
        .await;
    let old_client = client(&server, directory.path(), "test/cache");
    let old_index = old_client
        .manifests()
        .fetch_artifact(&"fixture-manifest".parse::<OciTag>().unwrap())
        .await
        .unwrap()
        .unwrap();
    changed.store(true, Ordering::SeqCst);
    let current = client(&server, directory.path(), "test/cache");
    let new_index = current
        .manifests()
        .fetch_artifact(&"fixture-manifest".parse::<OciTag>().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        new_index.digest(),
        old_index.digest(),
        "可变入口不能从旧副本返回"
    );
    assert_eq!(
        current
            .manifests()
            .fetch_artifact(&first_digest)
            .await
            .unwrap()
            .unwrap()
            .digest(),
        &first_digest
    );
    assert_eq!(current.transport().metadata_cache_stats().unwrap().hits, 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    assert!(
        current
            .manifests()
            .get_with_digest_and_size(&first_digest, widen(first.len()).checked_add(1).unwrap())
            .await
            .is_err(),
        "本地命中也不能绕过描述符大小校验"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
    server.reset().await;
    Mock::given(method("HEAD"))
        .and(path_regex(".*/manifests/sha256:.*"))
        .respond_with(ResponseTemplate::new(200).insert_header("Content-Length", "1"))
        .mount(&server)
        .await;
    assert!(
        current
            .manifests()
            .fetch_artifact(&first_digest)
            .await
            .is_err()
    );
    server.reset().await;
    assert!(
        current
            .manifests()
            .get_with_digest(&first_digest)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        current
            .manifests()
            .fetch_artifact(&first_digest)
            .await
            .unwrap()
            .is_none()
    );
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
        .and(path_regex(".*/manifests/nixcache-initialized"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;
    let oci = client(&server, directory.path(), "test/cache");
    let digest = oci.manifests().initial_marker_digest().unwrap();
    oci.manifests().write_initial_marker().await.unwrap();
    let size = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .find(|request| {
            request
                .url
                .path()
                .ends_with("/manifests/nixcache-initialized")
        })
        .unwrap()
        .body
        .len();
    let next = client(&server, directory.path(), "test/cache");
    Mock::given(method("HEAD"))
        .and(path_regex(".*/manifests/sha256:.*"))
        .respond_with(ResponseTemplate::new(200).insert_header("Content-Length", size.to_string()))
        .mount(&server)
        .await;
    let uploaded = next
        .manifests()
        .fetch_artifact(&digest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(uploaded.digest(), &digest);
    assert_eq!(next.transport().metadata_cache_stats().unwrap().hits, 1);
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method.as_str() != "GET")
    );
    let before = files(directory.path()).len();
    assert!(oci.manifests().set_paused(true).await.is_err());
    assert_eq!(files(directory.path()).len(), before);
}

// 复现 GC 读取 GHCR 归档时在收到 HTTP 响应头之前断连。若客户端继续请求，
// 在指定次数后返回完整归档，便于区分成功恢复、提前退出和超过重试上限。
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
        &"test/cache".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        transport,
        OciReadLimits::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn archive_disconnect_retries_only_the_failed_read() {
    let bytes = b"retried archive";
    let directory = tempdir().unwrap();
    let transport = ReqwestTransport::default().with_metadata_cache(directory.path());
    let oci = disconnecting_client(transport, 1, bytes).await;
    let object = descriptor(bytes);
    assert_eq!(
        oci.blobs().get_descriptor(&object).await.unwrap(),
        bytes.as_slice()
    );
    let stats = oci.transport().metadata_cache_stats().unwrap();
    assert_eq!(stats.get_requests, 2);
    assert_eq!(stats.retries, 1);
    assert_eq!(stats.retry_wait_millis, 250);
    assert_eq!(stats.hits, 0);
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
        let result = oci.blobs().get_descriptor(&descriptor(bytes)).await;
        assert!(
            matches!(result, Err(OciError::Transport { source: TransportError::ConnectionFailed { source, .. }, .. })
                if source.is_request() && source.url().is_none())
        );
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
async fn transient_failures_are_counted_and_archive_bodies_are_not_cached() {
    let server = MockServer::start().await;
    let directory = tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let bytes = Bytes::from_static(b"eventually available archive");
    let body = bytes.clone();
    Mock::given(method("GET"))
        .and(path_regex(".*/blobs/.*"))
        .respond_with(move |_: &Request| {
            if observed
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_add(1))
                .expect("测试请求计数")
                < 2
            {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200).set_body_bytes(body.to_vec())
            }
        })
        .mount(&server)
        .await;
    let oci = client(&server, directory.path(), "test/cache");
    let object = descriptor(&bytes);
    assert_eq!(oci.blobs().get_descriptor(&object).await.unwrap(), bytes);
    let stats = oci.transport().metadata_cache_stats().unwrap();
    assert_eq!(stats.get_requests, 3);
    assert_eq!(stats.retries, 2);
    assert_eq!(stats.retry_wait_millis, 750);
    assert_eq!(stats.requested_wait_millis, 750);
    assert_eq!(oci.blobs().get_descriptor(&object).await.unwrap(), bytes);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn loopback_registry_cannot_reach_github_packages() {
    let server = MockServer::start().await;
    let directory = tempdir().unwrap();
    let oci = client(&server, directory.path(), "test/cache");
    let api = oci.github().unwrap();
    assert!(api.visibility().await.unwrap().is_none());
    assert!(
        oci.deletion()
            .delete_entire_package(
                &"sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .parse()
                    .unwrap()
            )
            .await
            .is_err()
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    assert!(
        requests
            .iter()
            .all(|r| r.url.path().contains("/packages/container/"))
    );
}

#[tokio::test]
async fn nar_head_retries_a_disconnect_before_checking_the_archive_size() {
    let bytes = b"archive";
    let directory = tempdir().unwrap();
    let transport = ReqwestTransport::default().with_metadata_cache(directory.path());
    let oci = disconnecting_client(transport, 1, bytes).await;
    let digest = ContentDigest::from_bytes(bytes);
    assert_eq!(
        oci.blobs().head_size(&digest).await.unwrap(),
        Some(widen(bytes.len()))
    );
    let stats = oci.transport().metadata_cache_stats().unwrap();
    assert_eq!(stats.head_requests, 2);
    assert_eq!(stats.retries, 1);
    assert_eq!(stats.retry_wait_millis, 250);
}

#[tokio::test]
async fn nar_head_stops_after_three_requests_including_inventory_retries() {
    // 第四次读取能成功，盘点预算也容许它，借此检测是否叠加了两套重试。
    let bytes = b"must not be reached";
    for transport in [
        ReqwestTransport::default(),
        ReqwestTransport::inventory(4).unwrap(),
    ] {
        let directory = tempdir().unwrap();
        let transport = transport.with_metadata_cache(directory.path());
        let oci = disconnecting_client(transport, 3, bytes).await;
        let digest = ContentDigest::from_bytes(bytes);
        assert!(matches!(
            oci.blobs().head_size(&digest).await,
            Err(OciError::Transport {
                source: TransportError::ConnectionFailed { .. },
                ..
            })
        ));
        if let Some(remaining) = oci.transport().remaining_requests() {
            assert_eq!(remaining, 1);
        } else {
            let stats = oci.transport().metadata_cache_stats().unwrap();
            assert_eq!(stats.head_requests, 3);
            assert_eq!(stats.retries, 2);
            assert_eq!(stats.retry_wait_millis, 750);
        }
    }
}

#[tokio::test]
async fn only_transient_head_statuses_are_retried() {
    for status in [403, 404, 502, 503, 504, 522, 524] {
        let server = MockServer::start().await;
        let directory = tempdir().unwrap();
        let oci = client(&server, directory.path(), "test/cache");
        let digest = ContentDigest::from_bytes(b"archive");
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(status))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let result = oci.blobs().head(&digest).await;
        let stats = oci.transport().metadata_cache_stats().unwrap();
        match status {
            403 => assert!(matches!(result, Err(OciError::BlobCheckFailed { .. }))),
            404 => assert!(!result.unwrap()),
            _ => assert!(result.unwrap()),
        }
        assert_eq!(stats.head_requests, if status >= 500 { 2 } else { 1 });
    }
}
