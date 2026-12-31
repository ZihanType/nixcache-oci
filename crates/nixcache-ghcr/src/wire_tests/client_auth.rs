use bytes::Bytes;
use error2::prelude::*;
use http::{HeaderMap, StatusCode};

use crate::{
    BearerChallenge, ContentDigest, MockResponse, MockRouterTransport, OciClient,
    RegistryCredentials, canonical_repository, error::oci_error,
};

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

#[tokio::test]
async fn read_view_never_inherits_a_writer_token() {
    let transport = MockRouterTransport::default();
    for body in [
        r#"{"token":"writer","expires_in":300}"#,
        r#"{"token":"reader","expires_in":300}"#,
    ] {
        transport.add_token_response(MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(body.as_bytes()),
        });
    }
    let writer = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::new("fixture").unwrap(),
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let challenge = BearerChallenge::new("https://ghcr.io/token", None, None).unwrap();
    assert_eq!(
        writer.get_token(&challenge).await.unwrap().authorization(),
        "Bearer writer"
    );
    let reader = writer.read_only();
    assert!(
        !reader
            .get_auth_headers()
            .await
            .contains_key("Authorization")
    );
    assert_eq!(
        reader.get_token(&challenge).await.unwrap().authorization(),
        "Bearer reader"
    );
    assert_eq!(
        writer.get_auth_headers().await["Authorization"],
        "Bearer writer"
    );
    assert_eq!(
        reader.get_auth_headers().await["Authorization"],
        "Bearer reader"
    );
    let (_, write) = transport.request_urls.pop().unwrap();
    let (_, read) = transport.request_urls.pop().unwrap();
    assert!(write.contains("push"));
    assert!(read.contains("pull") && !read.contains("push"));
    assert!(transport.request_urls.is_empty());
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
