use bytes::Bytes;
use error2::prelude::*;
use http::{HeaderMap, StatusCode};
use nixcache_ghcr::error::oci_error;
use nixcache_ghcr::{BearerChallenge, MockResponse, MockRouterTransport, OciClient};
use nixcache_ghcr::{ContentDigest, RegistryCredentials, canonical_repository};

#[test]
fn rejects_custom_hosts_and_package_paths() {
    for (host, repo) in [
        ("registry.invalid", "team/project"),
        ("ghcr.io", "team/project/nix-cache"),
    ] {
        let transport = MockRouterTransport::default();
        assert!(
            canonical_repository(repo)
                .and_then(|repo| OciClient::with_transport(
                    host,
                    &repo,
                    RegistryCredentials::anonymous(),
                    true,
                    transport.clone(),
                    Default::default()
                ))
                .is_err()
        );
        assert!(transport.request_urls.is_empty());
    }
}

#[tokio::test]
async fn token_exchange_failure_is_visible() {
    let transport = MockRouterTransport::default();
    transport.add_route(
        "GET",
        "/token",
        MockResponse {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        },
    );
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::new("fallback-token").unwrap(),
        true,
        transport,
        Default::default(),
    )
    .unwrap();
    let challenge = BearerChallenge::new(
        "https://ghcr.io/token",
        Some("ghcr.io".to_string()),
        Some("repository:test/repo/nix-cache:pull,push".to_string()),
    )
    .unwrap();
    assert!(client.get_token(&challenge).await.is_err());
    let foreign = BearerChallenge::new("https://other.example/token", None, None).unwrap();
    let calls = client.transport().request_urls.len();
    assert!(client.get_token(&foreign).await.is_err());
    assert_eq!(client.transport().request_urls.len(), calls);
}

#[test]
fn oci_error_display_includes_status_and_target() {
    assert!(
        format!(
            "{}",
            oci_error::BlobUploadFailed2 {
                status: StatusCode::BAD_REQUEST
            }
            .build()
        )
        .contains("400")
    );
    assert!(
        format!(
            "{}",
            oci_error::BlobDownloadFailed2 {
                status: StatusCode::INTERNAL_SERVER_ERROR
            }
            .build()
        )
        .contains("500")
    );
    assert_eq!(
        format!(
            "{}",
            oci_error::BlobNotFound2 {
                digest: ContentDigest::from_bytes(b"test")
            }
            .build()
        ),
        format!(
            "Target blob '{}' not found on registry",
            ContentDigest::from_bytes(b"test")
        )
    );
}
