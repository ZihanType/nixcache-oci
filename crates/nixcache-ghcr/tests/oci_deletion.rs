use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use nixcache_ghcr::{MockResponse, MockRouterTransport, OciClient};
use serde_json::json;

const PACKAGE: &str = "/orgs/team/packages/container/project%2Fnix-cache";

fn package_client() -> OciClient<MockRouterTransport> {
    OciClient::with_transport(
        "ghcr.io",
        "team/project",
        "token",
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
            json!({
                "name":"project/nix-cache", "package_type":"container", "visibility":"private",
                "id":1, "owner":{"login":"team","id":2,"type":"Organization"}, "version_count":101
            })
            .to_string(),
        ),
    );
    let untagged = |id| json!({"id":id,"metadata":{"container":{"tags":[]}}});
    let mut versions = (1..=100).map(untagged).collect::<Vec<_>>();
    versions[0]["metadata"] = json!({"container":{"tags":["old", "alias"]}});
    transport.add_route(
        "GET",
        &format!("{PACKAGE}/versions?per_page=100&page=1"),
        response(json!(versions).to_string()),
    );
    transport.add_route(
        "GET",
        &format!("{PACKAGE}/versions?per_page=100&page=2"),
        response(json!([untagged(101)]).to_string()),
    );
    let summary = client.deletion().preview_package().await.unwrap();
    assert_eq!(summary.visibility, "private");
    assert_eq!(summary.versions, 101);
    assert_eq!(summary.tags, 2);
    assert_eq!(summary.untagged_versions, 100);
    assert!(transport.delete_requests.pop().is_none());
}

#[tokio::test]
async fn preview_refuses_an_unconfirmed_target() {
    let client = package_client();
    client.transport().add_route(
        "GET",
        PACKAGE,
        response(
            json!({
                "name":"another/nix-cache", "package_type":"container", "visibility":"private",
                "id":1, "owner":{"login":"team","id":2,"type":"Organization"}, "version_count":1
            })
            .to_string(),
        ),
    );
    assert!(client.deletion().preview_package().await.is_err());
    assert!(client.transport().delete_requests.pop().is_none());
}
