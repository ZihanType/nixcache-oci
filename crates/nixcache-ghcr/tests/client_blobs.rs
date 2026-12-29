use bytes::Bytes;
use futures_util::StreamExt;
use http::{HeaderMap, HeaderValue, StatusCode};
use nixcache_ghcr::RegistryCredentials;
use nixcache_ghcr::{
    ContentDigest, HashingStream, MockResponse, MockRouterTransport, OciClient, OciError,
    OciReadLimits, StreamHashStatus, TransportError,
};
use std::io::ErrorKind;

#[tokio::test]
async fn ghcr_upload_uses_two_step_put_and_reuses_existing_blob() {
    let transport = MockRouterTransport::default();
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::new("token123").unwrap(),
        true,
        transport,
        Default::default(),
    )
    .unwrap();
    let data = Bytes::from_static(b"streamed nar xz chunk data for test");
    let stream = Box::pin(futures_util::stream::iter(vec![
        Ok::<Bytes, TransportError>(data.clone()),
    ]));
    let (digest, size) = client.blobs().push_stream(stream).await.unwrap();
    assert_eq!(size, data.len() as u64);
    assert_eq!(digest, ContentDigest::from_bytes(&data));
    let transport = client.transport();
    for method in ["HEAD", "POST", "PUT"] {
        let (actual, url) = transport.request_urls.pop().unwrap();
        assert_eq!(actual, method);
        if method == "PUT" {
            assert!(url.ends_with(&format!("?digest={digest}")));
        }
    }
    assert_eq!(transport.put_requests.pop().unwrap().body, data);
    assert_eq!(client.blobs().push_bytes(data).await.unwrap(), digest);
    assert_eq!(transport.request_urls.pop().unwrap().0, "HEAD");
    assert!(transport.request_urls.is_empty());
}

#[tokio::test]
async fn stream_hash_state_is_shared_without_losing_progress() {
    let input = futures_util::stream::iter(vec![
        Ok::<Bytes, TransportError>(Bytes::from_static(b"chunk1 ")),
        Ok::<Bytes, TransportError>(Bytes::from_static(b"chunk2")),
    ]);
    let (mut stream, stream_state) = HashingStream::new(input);
    let state_clone = stream_state.clone();
    while let Some(item) = stream.next().await {
        assert!(item.is_ok());
    }
    assert_eq!(stream_state.bytes_streamed(), 13);
    assert_eq!(state_clone.bytes_streamed(), 13);
    let expected = ContentDigest::from_bytes(b"chunk1 chunk2");
    assert_eq!(stream_state.status(), StreamHashStatus::Complete);
    assert_eq!(stream_state.digest(), Some(expected.clone()));
    assert_eq!(state_clone.digest(), Some(expected));
    assert!(stream.next().await.is_none());
    assert_eq!(stream_state.status(), StreamHashStatus::Complete);
}

#[tokio::test]
async fn incomplete_stream_never_exposes_digest_and_drop_marks_it_aborted() {
    let input = futures_util::stream::iter(vec![
        Ok::<Bytes, TransportError>(Bytes::from_static(b"first")),
        Ok::<Bytes, TransportError>(Bytes::from_static(b"second")),
    ]);
    let (mut stream, state) = HashingStream::new(input);
    assert_eq!(state.status(), StreamHashStatus::InProgress);
    assert_eq!(state.digest(), None);
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        Bytes::from_static(b"first")
    );
    assert_eq!(state.bytes_streamed(), 5);
    assert_eq!(state.status(), StreamHashStatus::InProgress);
    assert_eq!(state.digest(), None);

    drop(stream);
    assert_eq!(state.status(), StreamHashStatus::Aborted);
    assert_eq!(state.digest(), None);
}

#[tokio::test]
async fn stream_hash_state_never_exposes_digest_after_input_error_or_later_eof() {
    let input = futures_util::stream::iter(vec![
        Ok::<Bytes, TransportError>(Bytes::from_static(b"partial")),
        Err(TransportError::Io(ErrorKind::ConnectionReset.into())),
    ]);
    let (mut stream, state) = HashingStream::new(input);
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        Bytes::from_static(b"partial")
    );
    assert!(stream.next().await.unwrap().is_err());
    assert_eq!(state.bytes_streamed(), 7);
    assert_eq!(state.status(), StreamHashStatus::Failed);
    assert!(state.digest().is_none());
    assert!(stream.next().await.is_none());
    assert_eq!(state.status(), StreamHashStatus::Failed);
    assert!(state.digest().is_none());
}

#[tokio::test]
async fn empty_stream_is_digestible_only_after_eof() {
    let (mut stream, state) =
        HashingStream::new(futures_util::stream::empty::<Result<Bytes, TransportError>>());
    assert_eq!(state.status(), StreamHashStatus::InProgress);
    assert_eq!(state.digest(), None);

    assert!(stream.next().await.is_none());
    assert_eq!(state.status(), StreamHashStatus::Complete);
    assert_eq!(
        state.digest(),
        Some(ContentDigest::from_bytes(&[])),
        "an explicitly observed empty-stream EOF has a valid digest"
    );
}

#[tokio::test]
async fn buffered_and_streamed_blob_reads_reject_digest_tampering() {
    let body = Bytes::from_static(b"integrity body");
    let body_digest = ContentDigest::from_bytes(&body);
    let wrong_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    let mut headers = HeaderMap::new();
    headers.insert(
        "Docker-Content-Digest",
        HeaderValue::from_static(wrong_digest),
    );
    let transport = MockRouterTransport::default();
    transport.add_route(
        "GET",
        &format!("/blobs/{body_digest}"),
        MockResponse {
            status: StatusCode::OK,
            headers,
            body: body.clone(),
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
    assert!(matches!(
        client.blobs().get(&body_digest).await,
        Err(OciError::HeaderDigestMismatch { .. })
    ));

    let stream_transport = MockRouterTransport::default();
    stream_transport.add_route(
        "GET",
        &format!("/blobs/{wrong_digest}"),
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body,
        },
    );
    let stream_client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        stream_transport,
        Default::default(),
    )
    .unwrap();
    let blob_stream = stream_client
        .blobs()
        .stream(&ContentDigest::parse(wrong_digest).unwrap())
        .await
        .unwrap();
    let mut body_stream = blob_stream.stream;
    assert!(body_stream.next().await.unwrap().is_ok());
    assert!(matches!(
        body_stream.next().await,
        Some(Err(OciError::DigestMismatch { .. }))
    ));
}

#[tokio::test]
async fn buffered_blob_reads_use_configured_limits() {
    let limits = OciReadLimits::default()
        .with_max_buffered_blob_bytes(3)
        .unwrap();
    let transport = MockRouterTransport::default();
    transport.add_route(
        "GET",
        "/blobs/sha256:0000000000000000000000000000000000000000000000000000000000000000",
        MockResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"four"),
        },
    );
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        transport,
        limits,
    )
    .unwrap();
    assert!(matches!(
        client
            .blobs()
            .get(
                &ContentDigest::parse(
                    "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                )
                .unwrap()
            )
            .await,
        Err(OciError::SizeLimitExceeded { limit: 3, .. })
    ));
}

#[tokio::test]
async fn incomplete_stream_is_never_sent_and_failed_put_aborts_its_session() {
    let transport = MockRouterTransport::default();
    let client = OciClient::with_transport(
        "ghcr.io",
        &"team/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let stream = Box::pin(futures_util::stream::iter([
        Ok(Bytes::from_static(b"partial")),
        Err(TransportError::Io(ErrorKind::Interrupted.into())),
    ]));
    assert!(client.blobs().push_stream(stream).await.is_err());
    assert!(transport.request_urls.is_empty());
    transport.add_route(
        "PUT",
        "/session-mock",
        MockResponse {
            status: StatusCode::FORBIDDEN,
            ..Default::default()
        },
    );
    assert!(
        client
            .blobs()
            .push_bytes(Bytes::from_static(b"body"))
            .await
            .is_err()
    );
    assert!(
        transport
            .delete_requests
            .pop()
            .unwrap()
            .ends_with("/session-mock")
    );
}
