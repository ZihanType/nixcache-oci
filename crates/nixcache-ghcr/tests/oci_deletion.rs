use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use nixcache_ghcr::Visibility;
use nixcache_ghcr::{MockResponse, MockRouterTransport, OciClient};
use nixcache_ghcr::{OciError, RegistryCredentials, error::DeletionError};
use serde::Serialize;
use serde_json::to_string;

#[derive(Serialize)]
struct Row {
    id: u64,
    metadata: Metadata,
}
#[derive(Serialize)]
struct Metadata {
    container: Container,
}
#[derive(Serialize)]
struct Container {
    tags: Vec<&'static str>,
}

const PACKAGE: &str = "/orgs/team/packages/container/project%2Fnix-cache";

fn package_client() -> OciClient<MockRouterTransport> {
    OciClient::with_transport(
        "ghcr.io",
        &"team/project".parse().unwrap(),
        RegistryCredentials::new("token").unwrap(),
        true,
        MockRouterTransport::default(),
        Default::default(),
    )
    .unwrap()
}

fn response(body: String) -> MockResponse {
    MockResponse {
        status: StatusCode::OK,
        headers: HeaderMap::new(),
        body: Bytes::from(body),
    }
}

#[tokio::test]
async fn preview_includes_untagged_history_without_reading_the_index() {
    let client = package_client();
    let transport = client.transport();
    transport.add_route(
        "GET",
        PACKAGE,
        response(
            r#"{"name":"project/nix-cache", "package_type":"container", "visibility":"private",
                "id":1,"owner":{"login":"team","id":2,"type":"Organization"},"version_count":101}"#
                .to_string(),
        ),
    );
    let untagged = |id| Row {
        id,
        metadata: Metadata {
            container: Container { tags: vec![] },
        },
    };
    let mut versions = (1..=100).map(untagged).collect::<Vec<_>>();
    versions[0].metadata.container.tags = vec!["old", "alias"];
    transport.add_route(
        "GET",
        &format!("{PACKAGE}/versions?per_page=100&page=1"),
        response(to_string(&versions).unwrap()),
    );
    transport.add_route(
        "GET",
        &format!("{PACKAGE}/versions?per_page=100&page=2"),
        response(to_string(&[untagged(101)]).unwrap()),
    );
    let summary = client.deletion().preview_package().await.unwrap();
    assert_eq!(summary.visibility(), Visibility::Private);
    assert_eq!(summary.versions(), 101);
    assert_eq!(summary.tags(), 2);
    assert_eq!(summary.untagged_versions(), 100);
    assert!(transport.delete_requests.pop().is_none());

    // 范围数量不变，但第二页更换了无标签版本。执行时必须重新取到这一页。
    let confirmation = summary.confirmation().unwrap();
    transport.add_route(
        "GET",
        &format!("{PACKAGE}/versions?per_page=100&page=2"),
        response(to_string(&[untagged(102)]).unwrap()),
    );
    let result = client.deletion().delete_entire_package(confirmation).await;
    assert!(matches!(
        result,
        Err(OciError::DeletionVerificationFailed {
            source: DeletionError::Confirmation { .. },
            ..
        })
    ));
    assert!(transport.delete_requests.is_empty());
}

#[tokio::test]
async fn preview_refuses_an_unconfirmed_target() {
    let client = package_client();
    client.transport().add_route(
        "GET",
        PACKAGE,
        response(
            r#"{"name":"another/nix-cache", "package_type":"container", "visibility":"private",
                "id":1,"owner":{"login":"team","id":2,"type":"Organization"},"version_count":1}"#
                .to_string(),
        ),
    );
    assert!(client.deletion().preview_package().await.is_err());
    assert!(client.transport().delete_requests.pop().is_none());
}
