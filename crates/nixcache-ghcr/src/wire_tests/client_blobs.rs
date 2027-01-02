use std::io::{Error as IoError, ErrorKind};

use bytes::Bytes;
use error2::prelude::*;
use futures_util::StreamExt;
use http::{HeaderMap, HeaderValue, StatusCode};
use nixcache_core::widen;

use crate::{
    ContentDigest, HashingStream, MockResponse, MockRouterTransport, OciClient, OciError,
    OciReadLimits, RegistryCredentials, StreamHashStatus, TransportError,
    error::{DescriptorError, DigestHeaderError, transport_error},
    range::RangeError,
};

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
    assert_eq!(size, widen(data.len()));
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
        Err(IoError::from(ErrorKind::ConnectionReset).context(transport_error::Io2)),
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
    let mut body_stream = blob_stream.into_stream();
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
        Err(IoError::from(ErrorKind::Interrupted).context(transport_error::Io2)),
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

#[tokio::test]
async fn partial_body_is_bounded_by_the_archive_and_checked_at_eof() {
    let transport = MockRouterTransport::default();
    let limits = OciReadLimits::default()
        .with_max_streamed_blob_bytes(6)
        .unwrap();
    let client = OciClient::with_transport(
        "ghcr.io",
        &"team/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        transport.clone(),
        limits,
    )
    .unwrap();
    let digest = ContentDigest::from_bytes(b"abcdef");
    let mut request = HeaderMap::new();
    request.insert("Range", "bytes=0-2".parse().unwrap());
    let response = |content_range: &'static str, length: &'static str, body: &'static [u8]| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Range", HeaderValue::from_static(content_range));
        headers.insert("Content-Length", HeaderValue::from_static(length));
        // 注册表可携带整包摘要。不能用前三字节的摘要与它比较。
        headers.insert("Docker-Content-Digest", digest.as_str().parse().unwrap());
        transport.get_responses.push(MockResponse {
            status: StatusCode::PARTIAL_CONTENT,
            headers,
            body: Bytes::from_static(body),
        });
    };
    let blobs = client.blobs();
    response("bytes 0-2/6", "3", b"abc");
    let response_part = blobs.stream_range(&digest, &request).await.unwrap();
    assert_eq!(response_part.content_length(), Some(3));
    let mut part = response_part.into_stream();
    assert_eq!(part.next().await.unwrap().unwrap(), "abc");
    assert!(part.next().await.is_none());

    response("bytes 0-2/6", "3", b"ab");
    let mut part = blobs
        .stream_range(&digest, &request)
        .await
        .unwrap()
        .into_stream();
    assert_eq!(part.next().await.unwrap().unwrap(), "ab");
    assert!(matches!(
        part.next().await,
        Some(Err(OciError::SizeMismatch {
            expected: 3,
            actual: 2,
            ..
        }))
    ));
    assert!(part.next().await.is_none());
    response("bytes 0-2/6", "2", b"ab");
    assert!(matches!(
        blobs.stream_range(&digest, &request).await,
        Err(OciError::InvalidDescriptor {
            source: DescriptorError::Range {
                source: RangeError::Length {
                    expected: 3,
                    actual: Some(2),
                    ..
                },
                ..
            },
            ..
        })
    ));
    response("bytes 0-2/7", "3", b"abc");
    assert!(matches!(
        blobs.stream_range(&digest, &request).await,
        Err(OciError::SizeLimitExceeded {
            limit: 6,
            actual: 7,
            ..
        })
    ));
}

#[tokio::test]
async fn unreadable_header_invalid_digest_and_wrong_digest_are_distinct_at_stream_eof() {
    let transport = MockRouterTransport::default();
    let oci = OciClient::with_transport(
        "ghcr.io",
        &"team/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let body = Bytes::from_static(b"abc");
    let digest = ContentDigest::from_bytes(&body);
    let other = ContentDigest::from_bytes(b"other");
    for header in [
        HeaderValue::from_bytes(&[0xff]).unwrap(),
        HeaderValue::from_static("<invalid UTF-8>"),
        other.as_str().parse().unwrap(),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert("Docker-Content-Digest", header.clone());
        transport.get_responses.push(MockResponse {
            status: StatusCode::OK,
            headers,
            body: body.clone(),
        });
        let mut stream = oci.blobs().stream(&digest).await.unwrap().into_stream();
        assert_eq!(stream.next().await.unwrap().unwrap(), body);
        let err = stream.next().await.unwrap().unwrap_err();
        if header.to_str().is_err() {
            assert!(matches!(
                err,
                OciError::InvalidDigestHeader {
                    source: DigestHeaderError::Unreadable { .. },
                    ..
                }
            ));
        } else if header == "<invalid UTF-8>" {
            assert!(
                matches!(err, OciError::InvalidDigestHeader{source:DigestHeaderError::Syntax { source, .. },..} if source.raw()=="<invalid UTF-8>")
            );
        } else {
            assert!(
                matches!(err, OciError::HeaderDigestMismatch{header,expected,..} if header==other && expected==digest)
            );
        }
        assert!(stream.next().await.is_none());
    }
}

#[tokio::test]
async fn rejected_upload_locations_do_not_send_a_put() {
    use crate::error::UploadLocationError;
    let transport = MockRouterTransport::default();
    let oci = OciClient::with_transport(
        "ghcr.io",
        &"team/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        true,
        transport.clone(),
        Default::default(),
    )
    .unwrap();
    let upload = |headers: HeaderMap| {
        transport.add_route(
            "POST",
            "/blobs/uploads/",
            MockResponse {
                status: StatusCode::ACCEPTED,
                headers,
                body: Bytes::new(),
            },
        );
    };
    let blobs = oci.blobs();
    let content = Bytes::from_static(b"abc");
    let mut headers = HeaderMap::new();
    upload(headers.clone());
    assert!(matches!(
        blobs.push_bytes(content.clone()).await,
        Err(OciError::UploadLocation {
            source: UploadLocationError::Missing { .. },
            ..
        })
    ));
    headers.insert("Location", HeaderValue::from_bytes(&[0xff]).unwrap());
    upload(headers.clone());
    assert!(matches!(
        blobs.push_bytes(content.clone()).await,
        Err(OciError::UploadLocation {
            source: UploadLocationError::Unreadable { .. },
            ..
        })
    ));
    headers.append("Location", HeaderValue::from_static("/upload/123"));
    upload(headers);
    assert!(matches!(
        blobs.push_bytes(content).await,
        Err(OciError::UploadLocation {
            source: UploadLocationError::Duplicate { .. },
            ..
        })
    ));
    assert!(transport.put_requests.is_empty());
}
