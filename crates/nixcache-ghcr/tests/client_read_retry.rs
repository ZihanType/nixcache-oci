use nixcache_ghcr::{OciTag, RegistryCredentials};
use std::{sync::atomic::Ordering, time::Duration};

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use nixcache_ghcr::{MockResponse, MockRouterTransport, OciClient};

fn response(status: u16) -> MockResponse {
    MockResponse {
        status: StatusCode::from_u16(status).unwrap(),
        headers: HeaderMap::new(),
        body: Bytes::from_static(b"{}"),
    }
}

fn client(transport: MockRouterTransport) -> OciClient<MockRouterTransport> {
    OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        true,
        transport,
        Default::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn transient_registry_reads_recover_inside_one_metadata_request() {
    // 真实故障是 GHCR 的 522/503 被直接传成 Nix 缓存的 502。
    for status in [502, 503, 504, 522, 524] {
        let transport = MockRouterTransport::default();
        transport.get_responses.push(response(status));
        transport.get_responses.push(response(200));
        assert_eq!(
            client(transport.clone())
                .manifests()
                .get_with_digest(&"fixture-manifest".parse::<OciTag>().unwrap())
                .await
                .unwrap()
                .unwrap()
                .body(),
            "{}"
        );
        assert_eq!(transport.call_count.load(Ordering::SeqCst), 2);
        assert_eq!(
            transport.sleep_durations.pop(),
            Some(Duration::from_millis(250))
        );
    }
}

#[tokio::test]
async fn persistent_registry_errors_have_a_bounded_retry_budget() {
    let transport = MockRouterTransport::default();
    for _ in 0..4 {
        transport.get_responses.push(response(522));
    }
    assert!(
        client(transport.clone())
            .manifests()
            .get_with_digest(&"fixture-manifest".parse::<OciTag>().unwrap())
            .await
            .is_err()
    );
    assert_eq!(transport.call_count.load(Ordering::SeqCst), 3);
    assert_eq!(
        transport.sleep_durations.pop(),
        Some(Duration::from_millis(250))
    );
    assert_eq!(
        transport.sleep_durations.pop(),
        Some(Duration::from_millis(500))
    );
    assert!(transport.sleep_durations.is_empty());
}

#[tokio::test]
async fn absence_and_permission_errors_are_not_transient_failures() {
    for status in [403, 404] {
        let transport = MockRouterTransport::default();
        transport.get_responses.push(response(status));
        let result = client(transport.clone())
            .manifests()
            .get_with_digest(&"fixture-manifest".parse::<OciTag>().unwrap())
            .await;
        if status == 404 {
            assert_eq!(result.unwrap(), None);
        } else {
            assert!(result.is_err());
        }
        assert_eq!(transport.call_count.load(Ordering::SeqCst), 1);
        assert!(transport.sleep_durations.is_empty());
    }
}

#[tokio::test]
async fn two_recovered_requests_retain_both_failures() {
    use std::sync::mpsc::channel;
    let transport = MockRouterTransport::default();
    for status in [503, 522, 200] {
        transport.get_responses.push(response(status));
    }
    let (send, received) = channel();
    let client = client(transport).observe_read_retries(move |retry| send.send(retry).unwrap());
    assert!(
        client
            .manifests()
            .get_with_digest(&"manifest".parse::<OciTag>().unwrap())
            .await
            .unwrap()
            .is_some()
    );
    let observations = received.try_iter().collect::<Vec<_>>();
    assert_eq!(observations.len(), 2);
    for (retry, (attempt, status)) in observations.iter().zip([(1, "503"), (2, "522")]) {
        assert_eq!(retry.attempt, attempt);
        assert!(retry.trace.contains(status));
        assert!(retry.trace.contains("client/request.rs:"));
    }
}
