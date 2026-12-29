use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use nixcache_core::{CacheIndexRoot, UploadLedger};
use nixcache_core::{json::from_slice, timestamp};
use nixcache_ghcr::RegistryCredentials;
use nixcache_ghcr::{ContentDigest, OciImageManifest};
use nixcache_ghcr::{MockResponse, MockRouterTransport, OciClient, OciError, OciReadLimits};
use time::UtcDateTime;

fn versions(transport: &MockRouterTransport, rows: &'static str) {
    transport.add_route(
        "GET",
        "/orgs/test/packages/container/cache%2Fnix-cache/versions",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(rows.as_bytes()),
        },
    );
}

fn client(transport: MockRouterTransport) -> OciClient<MockRouterTransport> {
    OciClient::with_transport(
        "ghcr.io",
        "test/cache",
        RegistryCredentials::anonymous(),
        true,
        transport,
        Default::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn unreadable_ledger_is_rejected_before_updating_the_tag() {
    let ledger =
        UploadLedger::new("test/cache".into(), "ghcr.io".into(), UtcDateTime::now()).unwrap();
    for limits in [
        OciReadLimits::default()
            .with_max_index_uncompressed_bytes(8)
            .unwrap(),
        OciReadLimits::default()
            .with_max_buffered_blob_bytes(8)
            .unwrap(),
    ] {
        let oci = OciClient::with_transport(
            "ghcr.io",
            "test/cache",
            RegistryCredentials::anonymous(),
            true,
            MockRouterTransport::default(),
            limits,
        )
        .unwrap();
        assert!(matches!(
            oci.retention().write_ledger(&ledger).await,
            Err(OciError::SizeLimitExceeded { limit: 8, .. })
        ));
        assert!(
            oci.manifests()
                .head("nixcache-upload-ledger")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn committed_layer_ignores_a_newer_uncommitted_ledger_blob() {
    let oci = client(MockRouterTransport::default());
    let first =
        UploadLedger::new("test/cache".into(), "ghcr.io".into(), UtcDateTime::now()).unwrap();
    let digest = oci.retention().write_ledger(&first).await.unwrap();
    let root = CacheIndexRoot::new("test/cache", "ghcr.io").unwrap();
    oci.indexes()
        .commit("cache-index", &root, &digest)
        .await
        .unwrap();
    let (index, _) = oci
        .indexes()
        .get_image_manifest("cache-index")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(index.layers[1], digest);
    assert!(
        oci.manifests()
            .head("nixcache-upload-ledger")
            .await
            .unwrap()
            .is_none()
    );
    let mut uncommitted = first.clone();
    uncommitted
        .set_updated(timestamp::parse("2020-01-01T00:00:00Z").unwrap())
        .unwrap();
    oci.retention().write_ledger(&uncommitted).await.unwrap();
    assert_eq!(
        oci.retention().read_ledger(&index).await.unwrap().unwrap(),
        first
    );
}

#[tokio::test]
async fn index_commit_waits_for_the_new_ledger_without_rewriting_the_tag() {
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    let root = CacheIndexRoot::new("test/cache", "ghcr.io").unwrap();
    let tag = "cache-index";
    let mut ledger =
        UploadLedger::new("test/cache".into(), "ghcr.io".into(), UtcDateTime::now()).unwrap();
    let previous = oci.retention().write_ledger(&ledger).await.unwrap();
    ledger
        .set_updated(timestamp::parse("2020-01-01T00:00:00Z").unwrap())
        .unwrap();
    let current = oci.retention().write_ledger(&ledger).await.unwrap();
    oci.indexes().commit(tag, &root, &previous).await.unwrap();
    let old = oci.manifests().get(tag).await.unwrap().unwrap();
    let stale = MockResponse {
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        body: Bytes::from(old),
    };

    // 分批回收只改变账本指针。首次 GET 仍返回删除前的有效索引。
    transport.get_responses.push(stale.clone());
    oci.indexes().commit(tag, &root, &current).await.unwrap();
    assert_eq!(transport.sleep_durations.len(), 1);
    let mut commits = 0;
    while let Some((method, url)) = transport.request_urls.pop() {
        if method == "PUT" && url.ends_with("/manifests/cache-index") {
            commits += 1;
        }
    }
    assert_eq!(commits, 2);

    // 一直读到旧版本时必须报错，不能让回收流程继续删除归档。
    transport.add_route("GET", "/manifests/cache-index", stale);
    assert!(matches!(
        oci.indexes().commit(tag, &root, &current).await,
        Err(OciError::IndexNotVisible { .. })
    ));
    assert_eq!(transport.sleep_durations.len(), 4);
}

#[tokio::test]
async fn permission_probe_only_deletes_its_exclusive_empty_version() {
    const TAG: &str = "nixcache-retention-permission-check";
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    // 第一次列举尚未看到新版本，应保留探测清单供下一次核对。
    versions(&transport, "[]");
    assert!(oci.retention().check_delete_permission().await.is_err());
    assert!(transport.delete_requests.is_empty());
    let (body, digest) = transport
        .stored_manifests
        .get_sync(TAG)
        .unwrap()
        .get()
        .clone();
    let manifest: OciImageManifest = from_slice(&body).unwrap();
    assert_eq!(manifest.layers[0].digest, manifest.config.digest);
    assert_eq!(manifest.layers[0].size, 2);

    let cache = ContentDigest::from_bytes(b"cache");
    let cache_row = format!(
        r#"{{"id":7,"name":"{cache}","metadata":{{"container":{{"tags":["cache-index"]}}}}}}"#
    );
    let probe_row =
        format!(r#"{{"id":9,"name":"{digest}","metadata":{{"container":{{"tags":["{TAG}"]}}}}}}"#);
    for response in [
        body,
        Bytes::from(format!("[{cache_row},{probe_row}]")),
        Bytes::from(format!("[{cache_row}]")),
    ] {
        transport.get_responses.push(MockResponse {
            status: StatusCode::OK,
            body: response,
            ..Default::default()
        });
    }
    oci.retention().check_delete_permission().await.unwrap();
    assert_eq!(transport.delete_requests.len(), 1);
    assert!(
        transport
            .delete_requests
            .pop()
            .unwrap()
            .ends_with("/versions/9")
    );
    while let Some((_, url)) = transport.request_urls.pop() {
        assert!(!url.contains("cache-index") && !url.contains("upload-ledger"));
    }
}
