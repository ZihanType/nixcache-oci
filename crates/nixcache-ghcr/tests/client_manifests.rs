use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use nixcache_core::json::from_str;
use nixcache_ghcr::{
    ContentDigest, DescriptorMediaType as Media, OciDescriptor, OciImageIndex, OciPlatform, OciTag,
    PreparedIndex, RegistryCredentials, SystemArch, build_image_index,
};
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
        (
            nar_media_type,
            streamed.checked_add(1).unwrap(),
            2,
            Some(streamed),
        ),
        (
            nar_media_type,
            1,
            buffered.checked_add(1).unwrap(),
            Some(buffered),
        ),
        ("application/octet-stream", buffered, 2, None),
        (
            "application/octet-stream",
            buffered.checked_add(1).unwrap(),
            2,
            Some(buffered),
        ),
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
                let layer = serde_json::to_string(&manifest.layers()[0]).unwrap();
                let json = manifest
                    .to_json_string()
                    .unwrap()
                    .replace(&layer, &format!("{layer},{layer}"));
                let mixed: OciImageManifest = from_str(&json).unwrap();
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
async fn raw_response_is_not_an_uploadable_image_or_index() {
    let raw = r#"{"schemaVersion": 2, "mediaType":"application/vnd.oci.image.manifest.v1+json"}"#;
    let transport = MockRouterTransport::default();
    transport.add_route(
        "GET",
        "/manifests/fixture-manifest",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from(raw),
        },
    );
    transport.add_route(
        "PUT",
        "/manifests/nixcache-initialized",
        MockResponse {
            status: StatusCode::FORBIDDEN,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let tag = "fixture-manifest".parse::<OciTag>().unwrap();
    let response = client
        .manifests()
        .get_with_digest(&tag)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.body(), raw);
    assert_eq!(
        response.digest(),
        &ContentDigest::from_bytes(raw.as_bytes())
    );
    assert!(client.manifests().fetch_artifact(&tag).await.is_err());
    assert!(PreparedIndex::parse(response.into_body()).is_err());
    assert!(transport.put_requests.is_empty());
    assert!(matches!(
        client.manifests().write_initial_marker().await,
        Err(OciError::ManifestPushFailed {
            status: StatusCode::FORBIDDEN,
            ..
        })
    ));
}

#[test]
fn image_index_checks_children_platforms_and_external_fields_at_construction() {
    use nixcache_ghcr::error::DescriptorError;
    let child = OciDescriptor {
        media_type: Media::Image,
        digest: ContentDigest::from_bytes(b"child"),
        size: 5,
        platform: Some(OciPlatform::from_system(&SystemArch::X86_64Linux)),
        annotations: None,
    };
    let index = build_image_index(vec![child.clone()], "ok").unwrap();
    let raw = index.to_json_string().unwrap();
    let extended = raw.replacen('{', r#"{"extension":{"extra":true},"#, 1);
    assert_eq!(from_str::<OciImageIndex>(&extended).unwrap(), index);
    assert!(
        from_str::<OciImageIndex>(&raw.replace(Media::Image.as_str(), Media::Config.as_str()))
            .is_err()
    );
    assert!(from_str::<OciImageIndex>(&raw.replacen('{', r#"{"x":1,"x":2,"#, 1)).is_err());
    assert!(
        matches!(build_image_index(vec![child.clone(),child.clone()], "duplicate"), Err(OciError::InvalidDescriptor { source: DescriptorError::DuplicatePlatform { digest: d, .. }, .. }) if d == child.digest)
    );
    let mut conflict = child.clone();
    conflict.annotations =
        Some([("org.nixos.nixcache.system".into(), "aarch64-linux".into())].into());
    assert!(matches!(
        build_image_index(vec![conflict], "conflict"),
        Err(OciError::InvalidDescriptor {
            source: DescriptorError::Conflict { .. },
            ..
        })
    ));
    let mut missing = child.clone();
    missing.platform = None;
    assert!(matches!(
        build_image_index(vec![missing], "missing"),
        Err(OciError::InvalidDescriptor {
            source: DescriptorError::NoPlatform { .. },
            ..
        })
    ));
    let mut config = child.clone();
    config.media_type = Media::Config;
    assert!(
        matches!(build_image_index(vec![config], "config"), Err(OciError::InvalidDescriptor { source: DescriptorError::ChildType { digest: d, .. }, .. }) if d==child.digest)
    );
}

#[tokio::test]
async fn head_requires_a_parsed_digest_and_distinguishes_missing_tag() {
    let transport = MockRouterTransport::default();
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let digest = ContentDigest::from_bytes(b"verified");
    let tag = "fixture".parse().unwrap();
    assert_eq!(client.manifests().head(&tag).await.unwrap(), None);
    for (name, value, valid) in [
        ("Docker-Content-Digest", digest.to_string(), true),
        ("ETag", format!(r#"W/"{digest}""#), true),
        ("ETag", "opaque".to_owned(), false),
        ("Docker-Content-Digest", "bad".to_owned(), false),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(name, value.parse().unwrap());
        transport.add_route(
            "HEAD",
            "/manifests/fixture",
            MockResponse {
                status: StatusCode::OK,
                headers,
                body: Bytes::new(),
            },
        );
        let result = client.manifests().head(&tag).await;
        if valid {
            assert_eq!(result.unwrap().as_ref(), Some(&digest));
        } else {
            assert!(matches!(result, Err(OciError::InvalidDigestHeader { .. })));
        }
    }

    let mut duplicate = HeaderMap::new();
    duplicate.append("ETag", digest.as_str().parse().unwrap());
    duplicate.append("ETag", digest.as_str().parse().unwrap());
    transport.add_route(
        "HEAD",
        "/manifests/fixture",
        MockResponse {
            status: StatusCode::OK,
            headers: duplicate,
            body: Bytes::new(),
        },
    );
    assert!(matches!(
        client.manifests().head(&tag).await,
        Err(OciError::InvalidDigestHeader { .. })
    ));
}

#[tokio::test]
async fn put_manifest_ensures_empty_config_blob() {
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
        "/manifests/nixcache-initialized",
        MockResponse {
            status: StatusCode::CREATED,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        true,
        transport,
        Default::default(),
    )
    .unwrap();
    assert!(client.manifests().write_initial_marker().await.is_ok());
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
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        transport,
        Default::default(),
    )
    .unwrap();
    assert!(
        client
            .manifests()
            .get_with_digest(&"valid-tag".parse::<OciTag>().unwrap())
            .await
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        client
            .manifests()
            .get_with_digest(&"invalid-utf8".parse::<OciTag>().unwrap())
            .await
            .unwrap_err(),
        OciError::InvalidUtf8Manifest { .. }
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
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        transport,
        Default::default(),
    )
    .unwrap();
    let result = client.manifests().list_tags().await.unwrap();
    assert_eq!(result.pages_fetched(), 3);
    assert_eq!(result.tags().len(), 201);
    assert_eq!(result.tags().first().map(OciTag::as_str), Some("tag-000"));
    assert_eq!(result.tags().last().map(OciTag::as_str), Some("tag-200"));
}

#[tokio::test]
async fn list_tags_accepts_an_empty_page_after_exactly_one_full_page() {
    let transport = MockRouterTransport::default();
    let page: Vec<String> = (0..100).map(|index| format!("tag-{index:03}")).collect();
    transport.add_route("GET", "/tags/list?n=100", tags_response(&page));
    transport.add_route("GET", "/tags/list?n=100&last=tag-099", tags_response(&[]));
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        transport,
        Default::default(),
    )
    .unwrap();
    let result = client.manifests().list_tags().await.unwrap();
    assert!(
        result
            .tags()
            .iter()
            .map(OciTag::as_str)
            .eq(page.iter().map(String::as_str))
    );
    assert_eq!(result.pages_fetched(), 2);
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
        &"test/repo".parse().unwrap(),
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
        &"test/repo".parse().unwrap(),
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
async fn list_tags_rejects_an_invalid_cursor_before_requesting_the_next_page() {
    let transport = MockRouterTransport::default();
    let mut first: Vec<String> = (0..99).map(|index| format!("tag-{index:03}")).collect();
    first.push("last +/% 测试".to_string());
    transport.add_route("GET", "/tags/list?n=100", tags_response(&first));
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let error = client.manifests().list_tags().await.unwrap_err();
    assert!(matches!(error, OciError::PaginationFailed { .. }));
    assert_eq!(transport.request_urls.len(), 1);
    assert!(transport.delete_requests.pop().is_none());
}

#[tokio::test]
async fn rejected_path_tags_keep_the_failing_field_without_a_registry_read() {
    use nixcache_ghcr::error::DescriptorError;
    let transport = MockRouterTransport::default();
    let client = OciClient::with_transport(
        "ghcr.io",
        &"team/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let key = "fixture:7UkoxijRwsbq6QM4kFmVYSlZJzpcY/k2NsFGFKyHN9E="
        .parse()
        .unwrap();
    let path = client.paths();
    let bad_hash = "nixcache-path-short-aaaaaaaa".parse().unwrap();
    let bad_archive = "nixcache-path-s66mzxpvicwk07gjbjfw9izjfa797vsw-abcd"
        .parse()
        .unwrap();
    assert!(
        matches!(path.read(&bad_hash,&key).await, Err(OciError::InvalidDescriptor { source: DescriptorError::TagHash{tag,..}, .. }) if tag==bad_hash)
    );
    assert!(
        matches!(path.read(&bad_archive,&key).await, Err(OciError::InvalidDescriptor { source: DescriptorError::TagArchive{tag,..}, .. }) if tag==bad_archive)
    );
    assert!(transport.request_urls.is_empty());
}
