use std::str::from_utf8;

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use nixcache_core::{CacheIndexRoot, UploadLedger, json::from_slice, timestamp};
use time::UtcDateTime;

use crate::{
    ContentDigest, INDEX_TAG, MockResponse, MockRouterTransport, OciClient, OciError,
    OciImageManifest, OciReadLimits, PreparedIndex, RegistryCredentials, error::DescriptorError,
};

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
        &"test/cache".parse().unwrap(),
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
            &"test/cache".parse().unwrap(),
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
                .head(&"nixcache-upload-ledger".parse().unwrap())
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
    let indexes = oci.indexes();
    let prepared = indexes
        .prepare(&root, &digest, UtcDateTime::now())
        .await
        .unwrap();
    indexes.commit_prepared(&prepared).await.unwrap();
    let (index, _) = oci
        .indexes()
        .get_image_manifest(&INDEX_TAG)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&index.layers()[1], digest.descriptor());
    assert!(
        oci.manifests()
            .head(&"nixcache-upload-ledger".parse().unwrap())
            .await
            .unwrap()
            .is_none()
    );
    let mut uncommitted = first.clone();
    uncommitted
        .set_updated(timestamp::parse("2099-01-01T00:00:00Z").unwrap())
        .unwrap();
    let second = oci.retention().write_ledger(&uncommitted).await.unwrap();
    assert_ne!(second.descriptor(), digest.descriptor());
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
    let tag = INDEX_TAG;
    let indexes = oci.indexes();
    let mut ledger =
        UploadLedger::new("test/cache".into(), "ghcr.io".into(), UtcDateTime::now()).unwrap();
    let previous = oci.retention().write_ledger(&ledger).await.unwrap();
    ledger
        .set_updated(timestamp::parse("2099-01-01T00:00:00Z").unwrap())
        .unwrap();
    let current = oci.retention().write_ledger(&ledger).await.unwrap();
    let previous = indexes
        .prepare(&root, &previous, UtcDateTime::now())
        .await
        .unwrap();
    indexes.commit_prepared(&previous).await.unwrap();
    let current = indexes
        .prepare(&root, &current, UtcDateTime::now())
        .await
        .unwrap();
    let old = oci
        .manifests()
        .get_with_digest(&tag)
        .await
        .unwrap()
        .unwrap()
        .into_body();
    let stale = MockResponse {
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        body: Bytes::from(old),
    };

    // 分批回收只改变账本指针。首次 GET 仍返回删除前的有效索引。
    transport.manifest_responses.push(stale.clone());
    indexes.commit_prepared(&current).await.unwrap();
    assert_eq!(transport.sleep_durations.len(), 1);
    let mut commits = 0usize;
    while let Some((method, url)) = transport.request_urls.pop() {
        if method == "PUT" && url.ends_with("/manifests/cache-index") {
            commits = commits.checked_add(1).unwrap();
        }
    }
    assert_eq!(commits, 2);

    // 一直读到旧版本时必须报错，不能让回收流程继续删除归档。
    transport.add_route("GET", "/manifests/cache-index", stale);
    assert!(
        matches!(indexes.commit_prepared(&current).await, Err(OciError::IndexNotVisible { actual:Some(actual), .. }) if &actual == previous.digest())
    );
    assert_eq!(transport.sleep_durations.len(), 4);
    transport.add_route(
        "GET",
        "/manifests/cache-index",
        MockResponse {
            status: StatusCode::NOT_FOUND,
            ..Default::default()
        },
    );
    assert!(
        matches!(indexes.commit_prepared(&current).await, Err(OciError::IndexNotVisible{actual:None,expected,..}) if &expected==current.digest())
    );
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
    assert_eq!(manifest.layers()[0].digest, manifest.config().digest);
    assert_eq!(manifest.layers()[0].size, 2);

    // 即使摘要和管理标记未变，配置或探测层大小有异也不能尝试删除。
    let text = from_utf8(&body).unwrap();
    for offset in text.match_indices(r#""size":2"#).map(|(offset, _)| offset) {
        let mut forged = text.to_owned();
        forged.replace_range(offset..offset.checked_add(8).unwrap(), r#""size":3"#);
        transport.manifest_responses.push(MockResponse {
            status: StatusCode::OK,
            body: Bytes::from(forged),
            ..Default::default()
        });
        assert!(matches!(
            oci.retention().check_delete_permission().await,
            Err(OciError::InvalidDescriptor {
                source: DescriptorError::ForeignProbe { .. },
                ..
            })
        ));
        assert!(transport.delete_requests.is_empty());
    }
    assert_eq!(text.matches(r#""size":2"#).count(), 2);
    let cache = ContentDigest::from_bytes(b"cache");
    let cache_row = format!(
        r#"{{"id":7,"name":"{cache}","metadata":{{"container":{{"tags":["cache-index"]}}}}}}"#
    );
    let probe_row =
        format!(r#"{{"id":9,"name":"{digest}","metadata":{{"container":{{"tags":["{TAG}"]}}}}}}"#);
    let package = |count: usize| {
        Bytes::from(format!(
            r#"{{"id":1,"name":"cache/nix-cache","package_type":"container","visibility":"private","owner":{{"login":"test","id":2,"type":"Organization"}},"version_count":{count}}}"#
        ))
    };
    // 列出后新增的标签会使删除资格失效。
    for response in [
        body.clone(),
        package(2),
        Bytes::from(format!("[{cache_row},{probe_row}]")),
        package(2),
        Bytes::from(probe_row.replace(&format!(r#""{TAG}""#), &format!(r#""{TAG}","another""#))),
    ] {
        transport.get_responses.push(MockResponse {
            status: StatusCode::OK,
            body: response,
            ..Default::default()
        });
    }
    assert!(oci.retention().check_delete_permission().await.is_err());
    assert!(transport.delete_requests.is_empty());
    for response in [
        body,
        package(2),
        Bytes::from(format!("[{cache_row},{probe_row}]")),
        package(2),
        Bytes::from(probe_row),
        package(1),
        Bytes::from(format!("[{cache_row}]")),
        package(1),
    ] {
        transport.get_responses.push(MockResponse {
            status: StatusCode::OK,
            body: response,
            ..Default::default()
        });
    }
    // 模拟 Packages 删除完成后，注册表按原摘要查询也已不可见。
    transport.add_route(
        "HEAD",
        &format!("/manifests/{digest}"),
        MockResponse {
            status: StatusCode::NOT_FOUND,
            ..Default::default()
        },
    );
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

#[tokio::test]
async fn frozen_index_requires_current_layers_and_preserves_original_bytes() {
    let transport = MockRouterTransport::default();
    let oci = client(transport.clone());
    let indexes = oci.indexes();
    let now = UtcDateTime::now();
    let root = CacheIndexRoot::new("test/cache", "ghcr.io").unwrap();
    let ledger = UploadLedger::new("test/cache".into(), "ghcr.io".into(), now).unwrap();
    let uploaded = oci.retention().write_ledger(&ledger).await.unwrap();
    let original = indexes.prepare(&root, &uploaded, now).await.unwrap();
    let body = format!(" {} ", original.body());
    let frozen = PreparedIndex::parse(body.clone()).unwrap();
    assert_eq!(frozen.created(), now);
    assert_ne!(frozen.digest(), original.digest());
    indexes.commit_prepared(&frozen).await.unwrap();
    assert_eq!(
        oci.manifests()
            .get_with_digest(&INDEX_TAG)
            .await
            .unwrap()
            .unwrap()
            .body(),
        body
    );
    let before = transport.put_requests.len();
    let digest = &uploaded.descriptor().digest;
    transport.add_route(
        "HEAD",
        &format!("/blobs/{digest}"),
        MockResponse {
            status: StatusCode::NOT_FOUND,
            ..Default::default()
        },
    );
    assert!(
        matches!(indexes.commit_prepared(&frozen).await, Err(OciError::BlobNotFound{digest:d, .. }) if d == *digest)
    );
    assert_eq!(before, transport.put_requests.len());
    let wrong = body.replace("global-index-v10", "foreign");
    assert!(PreparedIndex::parse(wrong).is_err());
    let wrong = body.replace(
        "application/vnd.nixcache.upload-ledger.v3+msgpack+zstd",
        "application/json",
    );
    assert!(PreparedIndex::parse(wrong).is_err());
}

#[test]
fn ledger_v3_messagepack_preserves_the_original_timestamp_and_rejects_extra_fields() {
    use crate::codec::{decode_metadata, encode_metadata};

    // v3 带字段名的 MessagePack 固定样本，带时区偏移和末尾零的原时间参与批次关联。
    const LEDGER: &[u8] = b"\x86\xa7version\x03\xa4repo\xaatest/cache\xa8registry\xa7ghcr.io\xa7updated\xd9\x202026-09-11T08:00:00.123400+08:00\xa7uploads\x80\xa9manifests\x80";
    let checked = decode_metadata::<UploadLedger>(LEDGER).unwrap();
    assert_eq!(checked.updated, "2026-09-11T08:00:00.123400+08:00");
    assert_eq!(encode_metadata(&checked).unwrap(), LEDGER);
    for field in [
        b"\xa5extra\xc0".as_slice(),
        b"\xa7version\x03",
        b"\xaarebuilt_at\xc0",
    ] {
        let mut invalid = LEDGER.to_vec();
        invalid[0] = 0x87;
        invalid.extend(field);
        assert!(decode_metadata::<UploadLedger>(&invalid).is_err());
    }
}
