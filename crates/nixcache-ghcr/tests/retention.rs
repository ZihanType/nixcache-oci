use std::collections::{BTreeMap, HashSet};

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use nixcache_core::{CacheIndexRoot, NarArtifact, UploadLedger};
use nixcache_ghcr::{
    MockResponse, MockRouterTransport, NarDigest, NarReclaimStatus, OciClient, OciError,
    OciReadLimits,
};
use serde_json::{Value, from_slice, json, to_vec};
use time::{SignedDuration, UtcDateTime};

fn versions(transport: &MockRouterTransport, rows: Value) {
    transport.add_route(
        "GET",
        "/orgs/test/packages/container/cache%2Fnix-cache/versions",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from(to_vec(&rows).unwrap()),
        },
    );
}

fn client(transport: MockRouterTransport) -> OciClient<MockRouterTransport> {
    OciClient::with_transport(
        "ghcr.io",
        "test/cache",
        "",
        true,
        transport,
        Default::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn unreadable_ledger_is_rejected_before_updating_the_tag() {
    let ledger = UploadLedger::new("test/cache".into(), "ghcr.io".into(), UtcDateTime::now());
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
            "",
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
    let first = UploadLedger::new("test/cache".into(), "ghcr.io".into(), UtcDateTime::now());
    let digest = oci.retention().write_ledger(&first).await.unwrap();
    let root = CacheIndexRoot::new("test/cache", "ghcr.io");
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
    uncommitted.updated = "2020-01-01T00:00:00Z".into();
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
    let root = CacheIndexRoot::new("test/cache", "ghcr.io");
    let tag = "cache-index";
    let mut ledger = UploadLedger::new("test/cache".into(), "ghcr.io".into(), UtcDateTime::now());
    let previous = oci.retention().write_ledger(&ledger).await.unwrap();
    ledger.updated = "2020-01-01T00:00:00Z".into();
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
async fn nar_anchor_is_reused_and_live_payload_is_never_deleted() {
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    let digest = NarDigest::new_sha256(&"a".repeat(64)).unwrap();
    let first = oci
        .retention()
        .ensure_nar(&digest, 42, false)
        .await
        .unwrap();
    let puts = transport.put_requests.len();
    let second = oci
        .retention()
        .ensure_nar(&digest, 42, false)
        .await
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(
        transport.put_requests.len(),
        puts,
        "续期不能创建另一个 NAR 版本"
    );
    let artifacts = BTreeMap::from([(digest.clone(), first)]);
    let live = HashSet::from([digest.clone()]);
    let report = oci
        .retention()
        .reclaim_nars(&artifacts, &live, 100)
        .await
        .unwrap();
    assert!(report.removed.is_empty());
    assert!(transport.delete_requests.is_empty());
    assert!(
        oci.retention()
            .ensure_nar(&digest, 99, false)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn large_nar_anchor_can_be_reused_without_buffering_the_payload() {
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    let digest = NarDigest::new_sha256(&"a".repeat(64)).unwrap();
    // 失败生产运行中 rustc-1.99.1 的压缩 NAR 大小；仅创建小型描述符，不分配 NAR。
    let compressed_size = 333_151_513;
    let first = oci
        .retention()
        .ensure_nar(&digest, compressed_size, false)
        .await
        .unwrap();
    let puts = transport.put_requests.len();
    let second = oci
        .retention()
        .ensure_nar(&digest, compressed_size, false)
        .await
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(transport.put_requests.len(), puts);
    while let Some((method, url)) = transport.request_urls.pop() {
        assert!(
            method != "GET" || !url.contains("/blobs/"),
            "复用 NAR 清单不能下载归档内容"
        );
    }
}

#[tokio::test]
async fn large_orphan_nar_can_be_discovered_and_reclaimed_without_downloading_it() {
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    let digest = NarDigest::new_sha256(&"b".repeat(64)).unwrap();
    // 与上传复现使用同一生产样本大小；GC 只读取清单和时间，不读取 NAR。
    let compressed_size = 333_151_513;
    let artifact = oci
        .retention()
        .ensure_nar(&digest, compressed_size, false)
        .await
        .unwrap();
    versions(
        &transport,
        json!([{"id":1,"name":artifact.manifest_digest,"created_at":"2020-01-01T00:00:00Z"}]),
    );
    let plan_versions = oci.github().unwrap().list_package_versions().await.unwrap();
    oci.indexes()
        .plan_history("current", &plan_versions, UtcDateTime::now(), 1)
        .await
        .unwrap();
    let mut known = BTreeMap::new();
    oci.retention()
        .discover_orphan_nars(
            &HashSet::new(),
            &mut known,
            UtcDateTime::now() + SignedDuration::days(1),
            &plan_versions,
        )
        .await
        .unwrap();
    assert_eq!(known, BTreeMap::from([(digest.clone(), artifact)]));
    let report = oci
        .retention()
        .reclaim_nars_with_observer(&known, &HashSet::new(), 1, |_, _| {
            versions(&transport, json!([]))
        })
        .await
        .unwrap();
    assert_eq!(report.deleted, HashSet::from([digest]));
    assert_eq!(report.remaining, 0);
    while let Some((method, url)) = transport.request_urls.pop() {
        assert!(
            method != "GET" || !url.contains("/blobs/"),
            "孤立 NAR 的发现和回收不能下载归档内容"
        );
    }
}

#[tokio::test]
async fn missing_payload_cannot_be_published_during_bootstrap_or_revival() {
    let oci = client(MockRouterTransport::default());
    let digest = NarDigest::new_sha256(&"b".repeat(64)).unwrap();
    assert!(oci.retention().ensure_nar(&digest, 42, true).await.is_err());
}

#[tokio::test]
async fn nar_manifest_must_match_the_payload_length_and_read_limit() {
    let transport = MockRouterTransport::default();
    let digest = NarDigest::new_sha256(&"b".repeat(64)).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("Content-Length", "41".parse().unwrap());
    transport.add_route(
        "HEAD",
        &format!("/blobs/{digest}"),
        MockResponse {
            status: StatusCode::OK,
            headers,
            body: Bytes::new(),
        },
    );
    let oci = client(transport.clone());
    assert!(matches!(
        oci.retention().ensure_nar(&digest, 42, true).await,
        Err(OciError::SizeMismatch {
            expected: 42,
            actual: 41,
            ..
        })
    ));
    let oversized = oci.limits().max_streamed_blob_bytes() + 1;
    assert!(matches!(
        oci.retention().ensure_nar(&digest, oversized, false).await,
        Err(OciError::SizeLimitExceeded { .. })
    ));
    assert!(transport.put_requests.is_empty());
}

#[tokio::test]
async fn extra_tags_do_not_extend_retention_but_managed_content_is_still_verified() {
    let transport = MockRouterTransport::default();
    transport.add_token_response(MockResponse {
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        body: Bytes::from_static(br#"{"token":"test-token","expires_in":3600}"#),
    });
    let oci = OciClient::with_transport(
        "ghcr.io",
        "test/cache",
        "fake-token",
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let digest = NarDigest::new_sha256(&"c".repeat(64)).unwrap();
    let artifact = oci
        .retention()
        .ensure_nar(&digest, 42, false)
        .await
        .unwrap();
    let route = "/orgs/test/packages/container/cache%2Fnix-cache/versions";
    transport.add_route("GET",route,MockResponse {
        status:StatusCode::OK, headers:HeaderMap::new(),
        body:Bytes::from(to_vec(&json!([{"id":12,"name":artifact.manifest_digest,"metadata":{"container":{"tags":[format!("nixcache-nar-{}","c".repeat(64)),"manual-alias"]}}}])).unwrap()),
    });
    let mut invalid = artifact.clone();
    invalid.compressed_size = 99;
    assert!(
        oci.retention()
            .reclaim_nars(
                &BTreeMap::from([(digest.clone(), invalid)]),
                &HashSet::new(),
                100
            )
            .await
            .is_err()
    );
    assert!(
        transport.delete_requests.is_empty(),
        "额外标签不能绕过受控内容校验"
    );
    let artifacts = BTreeMap::from([(digest.clone(), artifact)]);
    let live = oci
        .retention()
        .reclaim_nars(&artifacts, &HashSet::from([digest.clone()]), 100)
        .await
        .unwrap();
    assert!(live.removed.is_empty());
    assert!(
        transport.delete_requests.is_empty(),
        "跨平台仍有引用时不得删除"
    );
    let mut events = Vec::new();
    let report = oci
        .retention()
        .reclaim_nars_with_observer(&artifacts, &HashSet::new(), 100, |digest, status| {
            events.push((digest.clone(), status));
            // 模拟 REST 删除成功后该版本从列表消失。
            transport.add_route(
                "GET",
                route,
                MockResponse {
                    status: StatusCode::OK,
                    headers: HeaderMap::new(),
                    body: Bytes::from_static(b"[]"),
                },
            );
        })
        .await
        .unwrap();
    assert_eq!(events, vec![(digest.clone(), NarReclaimStatus::Deleted)]);
    assert_eq!(report.deleted, HashSet::from([digest]));
    assert_eq!(report.remaining, 0);
    assert_eq!(transport.delete_requests.len(), 1);
    assert!(
        transport
            .delete_requests
            .pop()
            .unwrap()
            .ends_with("/versions/12")
    );
}

#[tokio::test]
async fn ghcr_already_deleted_version_is_idempotently_checkpointed() {
    let transport = MockRouterTransport::default();
    transport.add_route(
        "GET",
        "/token",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(br#"{"token":"test-token","expires_in":3600}"#),
        },
    );
    transport.add_route(
        "GET",
        "/orgs/test/packages/container/cache%2Fnix-cache/versions",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"[]"),
        },
    );
    let oci = OciClient::with_transport(
        "ghcr.io",
        "test/cache",
        "fake-token",
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let digest = NarDigest::new_sha256(&"e".repeat(64)).unwrap();
    let report = oci
        .retention()
        .reclaim_nars(
            &BTreeMap::from([(
                digest.clone(),
                NarArtifact {
                    manifest_digest: format!("sha256:{}", "f".repeat(64)),
                    compressed_size: 42,
                },
            )]),
            &HashSet::new(),
            100,
        )
        .await
        .unwrap();
    assert_eq!(report.removed, HashSet::from([digest.clone()]));
    assert_eq!(report.already_absent, HashSet::from([digest]));
    assert!(report.deleted.is_empty());
    assert_eq!(report.remaining, 0);
    assert!(transport.delete_requests.is_empty());
}

#[tokio::test]
async fn ledger_namespace_mismatch_is_rejected_before_any_write() {
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    let ledger = UploadLedger::new("other/cache".into(), "ghcr.io".into(), UtcDateTime::now());
    assert!(oci.retention().write_ledger(&ledger).await.is_err());
    assert!(transport.put_requests.is_empty());
    assert!(transport.request_urls.is_empty());
}

#[tokio::test]
async fn concurrent_missing_tag_observations_create_the_same_ghcr_version() {
    let transport = MockRouterTransport::default();
    transport.add_route(
        "GET",
        "/token",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(br#"{"token":"test-token","expires_in":3600}"#),
        },
    );
    let oci = OciClient::with_transport(
        "ghcr.io",
        "test/cache",
        "fake-token",
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let digest = NarDigest::new_sha256(&"1".repeat(64)).unwrap();
    // 先预热认证，再模拟两个上传者各自观察到 tag 不存在。
    oci.blobs().head(digest.as_str()).await.unwrap();
    for _ in 0..2 {
        transport.get_responses.push(MockResponse {
            status: StatusCode::NOT_FOUND,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        });
    }
    let first = oci
        .retention()
        .ensure_nar(&digest, 42, false)
        .await
        .unwrap();
    let second = oci
        .retention()
        .ensure_nar(&digest, 42, false)
        .await
        .unwrap();
    assert_eq!(
        first.manifest_digest, second.manifest_digest,
        "并发不能为同一 NAR 留下不同历史版本"
    );
}

#[tokio::test]
async fn completed_deletions_are_observed_even_if_a_later_archive_fails() {
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    let first = NarDigest::new_sha256(&"1".repeat(64)).unwrap();
    let second = NarDigest::new_sha256(&"2".repeat(64)).unwrap();
    let one = oci.retention().ensure_nar(&first, 42, false).await.unwrap();
    let two = oci
        .retention()
        .ensure_nar(&second, 43, false)
        .await
        .unwrap();
    versions(
        &transport,
        json!([{"id":1,"name":one.manifest_digest},{"id":2,"name":two.manifest_digest}]),
    );
    transport.add_route(
        "DELETE",
        "/versions/2",
        MockResponse {
            status: StatusCode::FORBIDDEN,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );
    let mut events = Vec::new();
    assert!(
        oci.retention()
            .reclaim_nars_with_observer(
                &BTreeMap::from([(first.clone(), one), (second, two)]),
                &HashSet::new(),
                100,
                |digest, status| events.push((digest.clone(), status)),
            )
            .await
            .is_err()
    );
    assert_eq!(events, vec![(first, NarReclaimStatus::Deleted)]);
}

#[tokio::test]
async fn a_retry_does_not_count_a_previously_deleted_version_again() {
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    let digest = NarDigest::new_sha256(&"3".repeat(64)).unwrap();
    let artifact = oci
        .retention()
        .ensure_nar(&digest, 42, false)
        .await
        .unwrap();
    versions(
        &transport,
        json!([{"id":1,"name":artifact.manifest_digest}]),
    );
    let artifacts = BTreeMap::from([(digest.clone(), artifact)]);
    let first = oci
        .retention()
        .reclaim_nars_with_observer(&artifacts, &HashSet::new(), 100, |_, _| {
            versions(&transport, json!([]));
            transport.stored_manifests.clear_sync();
        })
        .await
        .unwrap();
    assert_eq!(first.deleted, HashSet::from([digest.clone()]));
    let mut events = Vec::new();
    let retry = oci
        .retention()
        .reclaim_nars_with_observer(&artifacts, &HashSet::new(), 100, |digest, status| {
            events.push((digest.clone(), status))
        })
        .await
        .unwrap();
    assert_eq!(
        events,
        vec![(digest.clone(), NarReclaimStatus::AlreadyAbsent)]
    );
    assert_eq!(retry.already_absent, HashSet::from([digest]));
    assert!(retry.deleted.is_empty());
}

#[tokio::test]
async fn a_version_removed_after_enumeration_is_not_counted_as_this_run_deleting_it() {
    let transport = MockRouterTransport::default();
    transport.add_token_response(MockResponse {
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        body: Bytes::from_static(br#"{"token":"test-token","expires_in":3600}"#),
    });
    let oci = OciClient::with_transport(
        "ghcr.io",
        "test/cache",
        "fake-token",
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let digest = NarDigest::new_sha256(&"4".repeat(64)).unwrap();
    let artifact = oci
        .retention()
        .ensure_nar(&digest, 42, false)
        .await
        .unwrap();
    let route = "/orgs/test/packages/container/cache%2Fnix-cache/versions";
    transport.add_route("GET",route,MockResponse {status:StatusCode::OK,headers:HeaderMap::new(),body:Bytes::from(to_vec(&json!([{"id":12,"name":artifact.manifest_digest,"metadata":{"container":{"tags":[]}}}])).unwrap())});
    transport.add_route(
        "DELETE",
        "/versions/12",
        MockResponse {
            status: StatusCode::NOT_FOUND,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );
    let mut events = Vec::new();
    let report = oci
        .retention()
        .reclaim_nars_with_observer(
            &BTreeMap::from([(digest.clone(), artifact)]),
            &HashSet::new(),
            100,
            |digest, status| {
                events.push((digest.clone(), status));
                transport.add_route(
                    "GET",
                    route,
                    MockResponse {
                        status: StatusCode::OK,
                        headers: HeaderMap::new(),
                        body: Bytes::from_static(b"[]"),
                    },
                );
            },
        )
        .await
        .unwrap();
    assert_eq!(
        events,
        vec![(digest.clone(), NarReclaimStatus::AlreadyAbsent)]
    );
    assert!(report.deleted.is_empty());
    assert_eq!(report.already_absent, HashSet::from([digest]));
}

#[tokio::test]
async fn permission_probe_only_deletes_its_exclusive_empty_version() {
    const TAG: &str = "nixcache-retention-permission-check";
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    // 第一次列举尚未看到新版本，应保留探测清单供下一次核对。
    versions(&transport, json!([]));
    assert!(oci.retention().check_delete_permission().await.is_err());
    assert!(transport.delete_requests.is_empty());
    let (body, digest) = transport
        .stored_manifests
        .get_sync(TAG)
        .unwrap()
        .get()
        .clone();
    let manifest: Value = from_slice(&body).unwrap();
    assert_eq!(
        manifest["layers"][0]["digest"],
        manifest["config"]["digest"]
    );
    assert_eq!(manifest["layers"][0]["size"], 2);

    for response in [
        manifest,
        json!([
            {"id": 7, "name":"sha256:cache", "metadata":{"container":{"tags":["cache-index"]}}},
            {"id": 9, "name":digest, "metadata":{"container":{"tags":[TAG]}}}
        ]),
        json!([{"id": 7, "name":"sha256:cache", "metadata":{"container":{"tags":["cache-index"]}}}]),
    ] {
        transport.get_responses.push(MockResponse {
            status: StatusCode::OK,
            body: Bytes::from(to_vec(&response).unwrap()),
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
