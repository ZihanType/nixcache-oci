use std::collections::{BTreeMap, HashSet};

use bytes::Bytes;
use chrono::{Duration, Utc};
use http::{HeaderMap, StatusCode};
use nixcache_core::{NarArtifact, UploadLedger};
use nixcache_oci::{
    GhcrDriver, MockResponse, MockRouterTransport, NarDigest, NarReclaimStatus, OciClient,
    UPLOAD_LEDGER_ANNOTATION, build_image_index,
};
use serde_json::{json, to_vec};

fn client(transport: MockRouterTransport) -> OciClient<MockRouterTransport> {
    OciClient::with_transport(
        "example.com",
        "test/cache",
        "",
        true,
        transport,
        Default::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn committed_pointer_ignores_a_newer_uncommitted_ledger_tag() {
    let oci = client(MockRouterTransport::default());
    let first = UploadLedger::new("test/cache".into(), "example.com".into(), Utc::now());
    let digest = oci.retention().write_ledger(&first).await.unwrap();
    let mut index = build_image_index(Vec::new(), "test");
    index
        .annotations
        .get_or_insert_default()
        .insert(UPLOAD_LEDGER_ANNOTATION.into(), digest);
    let mut uncommitted = first.clone();
    uncommitted.updated = "2020-01-01T00:00:00Z".into();
    oci.retention().write_ledger(&uncommitted).await.unwrap();
    assert_eq!(
        oci.retention().read_ledger(&index).await.unwrap().unwrap(),
        first
    );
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
    let mut known = BTreeMap::new();
    oci.retention()
        .discover_orphan_nars(&HashSet::new(), &mut known, Utc::now() + Duration::days(1))
        .await
        .unwrap();
    assert_eq!(known, BTreeMap::from([(digest.clone(), artifact)]));
    let report = oci
        .retention()
        .reclaim_nars(&known, &HashSet::new(), 1)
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
async fn extra_tags_do_not_extend_retention_but_managed_content_is_still_verified() {
    let transport = MockRouterTransport::default();
    transport.add_token_response(MockResponse {
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        body: Bytes::from_static(br#"{"token":"test-token","expires_in":3600}"#),
    });
    let oci = OciClient::new(
        "ghcr.io",
        "test/cache",
        "fake-token",
        true,
        GhcrDriver,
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
    let oci = OciClient::new(
        "ghcr.io",
        "test/cache",
        "fake-token",
        true,
        GhcrDriver,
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
    let ledger = UploadLedger::new("other/cache".into(), "example.com".into(), Utc::now());
    assert!(oci.retention().write_ledger(&ledger).await.is_err());
    assert!(transport.put_requests.is_empty());
    assert!(transport.posted_bodies.is_empty());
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
    let oci = OciClient::new(
        "ghcr.io",
        "test/cache",
        "fake-token",
        true,
        GhcrDriver,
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
    transport.add_route(
        "DELETE",
        &format!("/manifests/{}", two.manifest_digest),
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
    let oci = client(transport);
    let digest = NarDigest::new_sha256(&"3".repeat(64)).unwrap();
    let artifact = oci
        .retention()
        .ensure_nar(&digest, 42, false)
        .await
        .unwrap();
    let artifacts = BTreeMap::from([(digest.clone(), artifact)]);
    let first = oci
        .retention()
        .reclaim_nars(&artifacts, &HashSet::new(), 100)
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
    let oci = OciClient::new(
        "ghcr.io",
        "test/cache",
        "fake-token",
        true,
        GhcrDriver,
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
async fn a_generic_registry_404_does_not_count_as_a_new_deletion() {
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    let digest = NarDigest::new_sha256(&"5".repeat(64)).unwrap();
    let artifact = oci
        .retention()
        .ensure_nar(&digest, 42, false)
        .await
        .unwrap();
    transport.add_route(
        "DELETE",
        &format!("/manifests/{}", artifact.manifest_digest),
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
            |digest, status| events.push((digest.clone(), status)),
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
