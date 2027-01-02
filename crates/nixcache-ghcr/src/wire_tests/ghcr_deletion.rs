use bytes::Bytes;
use http::{HeaderMap, StatusCode};

use crate::{
    GitHubPackagesClient, MockResponse, MockRouterTransport, OciClient, OciError,
    RegistryCredentials, VersionId,
    backend::ghcr::{Operation, PackageError},
};

#[tokio::test]
async fn test_ghcr_packages_client_owner_routing_org_success() {
    let transport = MockRouterTransport::default();
    // Org endpoint returns 200 with versions JSON
    let versions_json = r#"[
        {
            "id": 101,
            "name": "sha256:abcd",
            "metadata": {
                "container": {
                    "tags": ["run-123", "run-123-x86_64-linux"]
                }
            }
        },
        {
            "id": 102,
            "name": "sha256:ef01",
            "metadata": {
                "container": {
                    "tags": ["run-124"]
                }
            }
        }
    ]"#;

    transport.add_route(
        "GET",
        "/orgs/my-org/packages/container/my-project%2Fnix-cache/versions",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(versions_json.as_bytes()),
        },
    );

    transport.add_route(
        "DELETE",
        "/orgs/my-org/packages/container/my-project%2Fnix-cache/versions/101",
        MockResponse {
            status: StatusCode::NO_CONTENT,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );

    let client = GitHubPackagesClient::new(
        transport,
        &RegistryCredentials::new("fake-token").unwrap(),
        &"my-org/my-project".parse().unwrap(),
    )
    .unwrap();

    assert_eq!(client.owner(), "my-org");
    assert_eq!(client.package_name(), "my-project%2Fnix-cache");

    let version_id = client
        .find_version_id_by_tag(&"run-123".parse().unwrap())
        .await
        .unwrap();
    assert_eq!(version_id, Some(VersionId::try_from(101).unwrap()));

    let del_res = client.delete_by_tag(&"run-123".parse().unwrap()).await;
    assert!(del_res.is_ok());

    let missing_tag = client
        .find_version_id_by_tag(&"run-999".parse().unwrap())
        .await
        .unwrap();
    assert_eq!(missing_tag, None);

    let del_missing = client.delete_by_tag(&"run-999".parse().unwrap()).await;
    assert!(del_missing.is_ok());
}

#[tokio::test]
async fn test_ghcr_packages_client_owner_routing_fallback_to_user() {
    let transport = MockRouterTransport::default();
    // Org endpoint returns 404, user endpoint returns 200
    transport.add_route(
        "GET",
        "/orgs/user1/packages/container/nix-cache%2Fnix-cache/versions",
        MockResponse {
            status: StatusCode::NOT_FOUND,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );

    let versions_json = r#"[
        {
            "id": 201,
            "name": "sha256:userblob",
            "metadata": {
                "container": {
                    "tags": ["run-555"]
                }
            }
        }
    ]"#;

    transport.add_route(
        "GET",
        "/users/user1/packages/container/nix-cache%2Fnix-cache/versions",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(versions_json.as_bytes()),
        },
    );

    transport.add_route(
        "DELETE",
        "/users/user1/packages/container/nix-cache%2Fnix-cache/versions/201",
        MockResponse {
            status: StatusCode::NO_CONTENT,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );

    let client = GitHubPackagesClient::new(
        transport,
        &RegistryCredentials::new("fake-token").unwrap(),
        &"user1/nix-cache".parse().unwrap(),
    )
    .unwrap();

    let version_id = client
        .find_version_id_by_tag(&"run-555".parse().unwrap())
        .await
        .unwrap();
    assert_eq!(version_id, Some(VersionId::try_from(201).unwrap()));

    let del_res = client.delete_by_tag(&"run-555".parse().unwrap()).await;
    assert!(del_res.is_ok());
}

#[test]
fn invalid_token_never_downgrades_to_anonymous_access() {
    assert!(RegistryCredentials::new("fixture\ntoken").is_err());
}

#[tokio::test]
async fn test_ghcr_packages_client_permission_denied_remedy_message() {
    let transport = MockRouterTransport::default();
    transport.add_route(
        "DELETE",
        "/orgs/test-org/packages/container/nix-cache%2Fnix-cache/versions/301",
        MockResponse {
            status: StatusCode::FORBIDDEN,
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"{\"message\":\"Resource not accessible by integration\"}"),
        },
    );

    let client = GitHubPackagesClient::new(
        transport,
        &RegistryCredentials::new("token-without-delete-scope").unwrap(),
        &"test-org/nix-cache".parse().unwrap(),
    )
    .unwrap();

    let err = client
        .delete_package_version(VersionId::try_from(301).unwrap())
        .await
        .unwrap_err();
    let OciError::PackageRequest {
        source: failure, ..
    } = err
    else {
        panic!("{err:?}")
    };
    assert_eq!(failure.target(), "test-org/nix-cache%2Fnix-cache");
    assert_eq!(
        failure.operation(),
        Operation::DeleteVersion(VersionId::try_from(301).unwrap())
    );
    assert_eq!(failure.status(), StatusCode::FORBIDDEN);
    assert!(failure.permission_denied());
    let details = failure.to_string();
    assert!(details.contains("delete:packages"));
    assert!(details.contains("packages: write"));
    assert!(!details.contains("integration"));
}

#[tokio::test]
async fn test_ghcr_client_integration_via_oci_client() {
    let transport = MockRouterTransport::default();
    let versions_json = r#"[
        {
            "id": 501,
            "name": "sha256:tagblob",
            "metadata": {
                "container": {
                    "tags": ["run-99"]
                }
            }
        }
    ]"#;

    transport.add_route(
        "GET",
        "/orgs/org1/packages/container/nix-cache%2Fnix-cache/versions",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(versions_json.as_bytes()),
        },
    );

    transport.add_route(
        "DELETE",
        "/orgs/org1/packages/container/nix-cache%2Fnix-cache/versions/501",
        MockResponse {
            status: StatusCode::NO_CONTENT,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );

    let oci = OciClient::with_transport(
        "ghcr.io",
        &"org1/nix-cache".parse().unwrap(),
        RegistryCredentials::new("gh-token").unwrap(),
        true,
        transport,
        Default::default(),
    )
    .unwrap();

    assert!(
        oci.deletion()
            .delete_tag(&"run-99".parse().unwrap())
            .await
            .is_ok()
    );
    assert!(
        oci.transport()
            .delete_requests
            .pop()
            .unwrap()
            .ends_with("/orgs/org1/packages/container/nix-cache%2Fnix-cache/versions/501")
    );
    // 即使 DELETE 端点允许，也不能跳过归属确认。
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
    assert!(oci.transport().delete_requests.pop().is_none());
}

#[test]
fn version_identity_requires_a_positive_number_on_every_input_path() {
    use nixcache_core::json::from_str;
    assert!(VersionId::try_from(0).is_err());
    assert!(from_str::<VersionId>("0").is_err());
    assert!(from_str::<VersionId>("null").is_err());
    assert_eq!(
        from_str::<VersionId>("7").unwrap(),
        VersionId::try_from(7).unwrap()
    );
}

#[tokio::test]
async fn partial_versions_never_authorize_retention() {
    use crate::ContentDigest;
    const SCOPE: &str = "/orgs/team/packages/container/project%2Fnix-cache";
    let digest = ContentDigest::from_bytes(b"manifest");
    for (raw, repeated_tag) in [
        (format!(r#"[{{"id":9,"name":"{digest}"}}]"#), false),
        (
            format!(
                r#"[{{"id":9,"id":9,"name":"{digest}","metadata":{{"container":{{"tags":[]}}}}}}]"#
            ),
            false,
        ),
        (
            format!(r#"[{{"id":0,"name":"{digest}","metadata":{{"container":{{"tags":[]}}}}}}]"#),
            false,
        ),
        (
            format!(
                r#"[{{"id":9,"name":"{digest}","metadata":{{"container":{{"tags":["a","a"]}}}}}}]"#
            ),
            true,
        ),
        (
            format!(
                r#"[{{"id":9,"name":"{digest}","created_at":"invalid","metadata":{{"container":{{"tags":[]}}}}}}]"#
            ),
            false,
        ),
    ] {
        let transport = MockRouterTransport::default();
        let response = |body| MockResponse {
            status: StatusCode::OK,
            body,
            ..Default::default()
        };
        transport.add_route("GET",SCOPE,response(Bytes::from_static(br#"{"id":1,"name":"project/nix-cache","package_type":"container","visibility":"private","owner":{"login":"team","id":2,"type":"Organization"},"version_count":1}"#)));
        transport.add_route(
            "GET",
            &format!("{SCOPE}/versions"),
            response(Bytes::from(raw)),
        );
        let client = GitHubPackagesClient::new(
            transport.clone(),
            &RegistryCredentials::anonymous(),
            &"team/project".parse().unwrap(),
        )
        .unwrap();
        let error = client.verified_versions().await.unwrap_err();
        if repeated_tag {
            assert!(matches!(
                error,
                OciError::PackageUnverified {
                    source: PackageError::Tags { .. },
                    ..
                }
            ));
        }
        assert!(transport.delete_requests.is_empty());
    }
}

#[tokio::test]
async fn version_page_errors_keep_operation_status_and_permissions() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::BAD_GATEWAY,
    ] {
        let transport = MockRouterTransport::default();
        transport.add_route(
            "GET",
            "/orgs/org/packages/container/repo%2Fnix-cache/versions?per_page=100&page=7",
            MockResponse {
                status,
                headers: HeaderMap::new(),
                body: Bytes::from_static(b"private details"),
            },
        );
        let api = GitHubPackagesClient::new(
            transport,
            &RegistryCredentials::anonymous(),
            &"org/repo".parse().unwrap(),
        )
        .unwrap();
        let err = api.version_page(7).await.unwrap_err();
        let OciError::PackageRequest {
            source: failure, ..
        } = err
        else {
            panic!("{err:?}")
        };
        assert_eq!(failure.status(), status);
        assert_eq!(failure.operation(), Operation::List { page: 7 });
        assert_eq!(
            failure.to_string().contains("read:packages"),
            status != StatusCode::BAD_GATEWAY
        );
        assert!(!failure.to_string().contains("private details"));
    }
}
