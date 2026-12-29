use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use nixcache_core::json::from_str;
use nixcache_ghcr::RegistryCredentials;
use nixcache_ghcr::{
    EMPTY_CONFIG_DIGEST, MockResponse, MockRouterTransport, OciClient, OciError, OciImageManifest,
    OciReadLimits,
};
use serde::Serialize;
use serde_json::to_vec;

#[test]
fn nar_descriptors_use_stream_limits_while_metadata_and_configs_remain_bounded() {
    let limits = OciReadLimits::default();
    let buffered = limits.max_buffered_blob_bytes();
    let streamed = limits.max_streamed_blob_bytes();
    let nar_media_type = "application/vnd.nixcache.nar.v1";
    // 描述符不分配内容；恰好等于各自上限可用，超出上限仍拒绝。
    for (media_type, layer_size, config_size, expected_limit) in [
        (nar_media_type, streamed, 2, None),
        (nar_media_type, streamed + 1, 2, Some(streamed)),
        (nar_media_type, 1, buffered + 1, Some(buffered)),
        ("application/octet-stream", buffered, 2, None),
        ("application/octet-stream", buffered + 1, 2, Some(buffered)),
    ] {
        let manifest: OciImageManifest = from_str(&format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",
            "config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{EMPTY_CONFIG_DIGEST}","size":{config_size}}},
            "layers":[{{"mediaType":"{media_type}","digest":"{EMPTY_CONFIG_DIGEST}","size":{layer_size}}}]}}"#
        )).unwrap();
        let result = manifest.validate_for(&limits, "test-manifest");
        match expected_limit {
            None => {
                result.unwrap();
                // 每个受控清单只描述一个归档，不允许再附一层可变元数据。
                let mut mixed = manifest;
                mixed.layers.push(mixed.layers[0].clone());
                assert!(mixed.validate_for(&limits, "mixed").is_err());
            }
            Some(expected) => assert!(
                matches!(result, Err(OciError::SizeLimitExceeded { limit, .. }) if limit == expected),
                "{media_type}: {result:?}"
            ),
        }
    }
}

fn tags_response(tags: &[String]) -> MockResponse {
    #[derive(Serialize)]
    struct Page<'a> {
        name: &'static str,
        tags: &'a [String],
    }
    MockResponse {
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        body: Bytes::from(
            to_vec(&Page {
                name: "test/repo",
                tags,
            })
            .unwrap(),
        ),
    }
}

#[tokio::test]
async fn get_and_put_manifest_use_manifest_client() {
    let manifest_content =
        r#"{"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json"}"#;
    let transport = MockRouterTransport::default();
    transport.add_route(
        "GET",
        "/manifests/fixture-manifest",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from(manifest_content),
        },
    );
    transport.add_route(
        "PUT",
        "/manifests/fail-tag",
        MockResponse {
            status: StatusCode::FORBIDDEN,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );
    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        true,
        transport,
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        client.manifests().get("fixture-manifest").await.unwrap(),
        Some(manifest_content.to_string())
    );
    assert!(
        client
            .manifests()
            .put("fixture-manifest", manifest_content)
            .await
            .is_ok()
    );
    assert!(matches!(
        client.manifests().put("fail-tag", manifest_content).await,
        Err(OciError::ManifestPushFailed(StatusCode::FORBIDDEN))
    ));
}

#[tokio::test]
async fn put_manifest_ensures_empty_config_blob() {
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"digest":"{}"}}}}"#,
        EMPTY_CONFIG_DIGEST
    );
    let transport = MockRouterTransport::default();
    transport.add_route(
        "HEAD",
        &format!("/blobs/{EMPTY_CONFIG_DIGEST}"),
        MockResponse {
            status: StatusCode::NOT_FOUND,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );
    transport.add_route(
        "POST",
        &format!("/blobs/uploads/?digest={EMPTY_CONFIG_DIGEST}"),
        MockResponse {
            status: StatusCode::CREATED,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );
    transport.add_route(
        "PUT",
        "/manifests/fixture-manifest",
        MockResponse {
            status: StatusCode::CREATED,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );
    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        true,
        transport,
        Default::default(),
    )
    .unwrap();
    assert!(
        client
            .manifests()
            .put("fixture-manifest", &manifest)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn get_manifest_with_digest_rejects_invalid_utf8() {
    let transport = MockRouterTransport::default();
    transport.add_route(
        "GET",
        "/manifests/valid-tag",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"{\"schemaVersion\":2}"),
        },
    );
    transport.add_route(
        "GET",
        "/manifests/invalid-utf8",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(&[0xff, 0xfe, 0xfd]),
        },
    );
    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        false,
        transport,
        Default::default(),
    )
    .unwrap();
    assert!(
        client
            .manifests()
            .get_with_digest("valid-tag")
            .await
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        client
            .manifests()
            .get_with_digest("invalid-utf8")
            .await
            .unwrap_err(),
        OciError::InvalidUtf8Manifest(_)
    ));
}

#[tokio::test]
async fn list_tags_collects_all_pages_with_context() {
    let transport = MockRouterTransport::default();
    let first: Vec<String> = (0..100).map(|index| format!("tag-{index:03}")).collect();
    let second: Vec<String> = (100..200).map(|index| format!("tag-{index:03}")).collect();
    let third = vec!["tag-200".to_string()];
    transport.add_route("GET", "/tags/list?n=100", tags_response(&first));
    transport.add_route(
        "GET",
        "/tags/list?n=100&last=tag-099",
        tags_response(&second),
    );
    transport.add_route(
        "GET",
        "/tags/list?n=100&last=tag-199",
        tags_response(&third),
    );

    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        false,
        transport,
        Default::default(),
    )
    .unwrap();
    let result = client.manifests().list_tags().await.unwrap();
    assert_eq!(result.pages_fetched, 3);
    assert_eq!(result.tags.len(), 201);
    assert_eq!(result.tags.first().map(String::as_str), Some("tag-000"));
    assert_eq!(result.tags.last().map(String::as_str), Some("tag-200"));
}

#[tokio::test]
async fn list_tags_accepts_an_empty_page_after_exactly_one_full_page() {
    let transport = MockRouterTransport::default();
    let page: Vec<String> = (0..100).map(|index| format!("tag-{index:03}")).collect();
    transport.add_route("GET", "/tags/list?n=100", tags_response(&page));
    transport.add_route("GET", "/tags/list?n=100&last=tag-099", tags_response(&[]));
    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        false,
        transport,
        Default::default(),
    )
    .unwrap();
    let result = client.manifests().list_tags().await.unwrap();
    assert_eq!(result.tags, page);
    assert_eq!(result.pages_fetched, 2);
}

#[tokio::test]
async fn list_tags_fails_closed_when_a_later_page_is_invalid() {
    let transport = MockRouterTransport::default();
    let first: Vec<String> = (0..100).map(|index| format!("tag-{index:03}")).collect();
    transport.add_route("GET", "/tags/list?n=100", tags_response(&first));
    transport.add_route(
        "GET",
        "/tags/list?n=100&last=tag-099",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"not json"),
        },
    );

    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        false,
        transport,
        Default::default(),
    )
    .unwrap();
    let error = client.manifests().list_tags().await.unwrap_err();
    assert!(matches!(
        error,
        OciError::PaginationFailed {
            pages_fetched: 1,
            collected_tags: 100,
            ..
        }
    ));
}

#[tokio::test]
async fn list_tags_rejects_a_duplicate_page_without_looping() {
    let transport = MockRouterTransport::default();
    let page: Vec<String> = (0..100).map(|index| format!("tag-{index:03}")).collect();
    transport.add_route("GET", "/tags/list?n=100", tags_response(&page));
    transport.add_route("GET", "/tags/list?n=100&last=tag-099", tags_response(&page));
    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        false,
        transport,
        Default::default(),
    )
    .unwrap();
    let error = client.manifests().list_tags().await.unwrap_err();
    assert!(matches!(
        error,
        OciError::PaginationFailed {
            pages_fetched: 2,
            collected_tags: 100,
            ..
        }
    ));
}

#[tokio::test]
async fn list_tags_percent_encodes_cursor_and_does_not_delete_on_failure() {
    let transport = MockRouterTransport::default();
    let mut first: Vec<String> = (0..99).map(|index| format!("tag-{index:03}")).collect();
    first.push("last +/% 测试".to_string());
    transport.add_route("GET", "/tags/list?n=100", tags_response(&first));
    transport.add_route(
        "GET",
        "/tags/list?n=100&last=last%20%2B%2F%25%20%E6%B5%8B%E8%AF%95",
        MockResponse {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );

    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let error = client.manifests().list_tags().await.unwrap_err();
    assert!(matches!(error, OciError::PaginationFailed { .. }));
    assert!(transport.delete_requests.pop().is_none());
}
