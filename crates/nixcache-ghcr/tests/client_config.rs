//! 同一进程的多个客户端各自选择运行来源、上传计量和远端操作日志。
use nixcache_ghcr::RegistryCredentials;
use std::{fs, path::Path, time::Duration};

use bytes::Bytes;
use http::HeaderMap;
use nixcache_core::json::from_str;
use nixcache_core::{CacheIndexRoot, UploadLedger};
use nixcache_ghcr::{
    ContentDigest, GhcrConfig, OciClient, OciError, OciTransport, ReqwestTransport,
    canonical_repository, create_tokio_reqwest_client,
};
use serde::{Deserialize, de::DeserializeOwned};
use tempfile::tempdir;
use time::UtcDateTime;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
enum Upload {
    Journal,
    Begin { object: Option<ContentDigest> },
    End { body_bytes: usize },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Operation {
    Write,
    Wait { retry: bool },
}

fn events<T: DeserializeOwned>(path: &Path) -> Vec<T> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn clients_isolate_upload_identities_and_remote_events_while_clones_share_them() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(201))
        .expect(2)
        .mount(&server)
        .await;
    let dir = tempdir().unwrap();
    let client = |name, private_metrics| {
        let config = GhcrConfig {
            upload_journal: Some(dir.path().join(format!("{name}.uploads"))),
            operations: Some(dir.path().join(format!("{name}.operations"))),
            private_metrics,
            ..Default::default()
        };
        create_tokio_reqwest_client(
            &server.uri(),
            &"org/cache".parse().unwrap(),
            RegistryCredentials::anonymous(),
            true,
            config,
        )
        .unwrap()
    };
    let private = client("private", true);
    let public = client("public", false);
    let body = Bytes::from_static(b"private bytes");
    let url = format!("{}/upload", server.uri());
    let cloned = private.clone();
    let (left, right) = tokio::join!(
        cloned
            .transport()
            .put_bytes(&url, HeaderMap::new(), body.clone()),
        public
            .transport()
            .put_bytes(&url, HeaderMap::new(), body.clone()),
    );
    assert!(left.unwrap().is_success() && right.unwrap().is_success());
    private.transport().retry_after(Duration::ZERO).await;
    public.transport().sleep(Duration::ZERO).await;

    let digest = ContentDigest::from_bytes(&body);
    for (name, private_metrics) in [("private", true), ("public", false)] {
        let uploads = events(&dir.path().join(format!("{name}.uploads")));
        assert_eq!(uploads.len(), 3);
        assert!(matches!(&uploads[0], Upload::Journal));
        assert!(
            matches!(&uploads[1], Upload::Begin{object} if object.as_ref()==private_metrics.then_some(&digest))
        );
        assert!(matches!(uploads[2], Upload::End{body_bytes} if body_bytes==body.len()));
        let operations = events(&dir.path().join(format!("{name}.operations")));
        assert!(
            matches!(operations.as_slice(), [Operation::Write,Operation::Wait{retry}] if *retry==private_metrics)
        );
    }
}

#[tokio::test]
async fn source_applies_only_to_run_metadata_and_never_selects_the_cache_target() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let host = server.address().to_string();
    let root = CacheIndexRoot::new("org/cache", &host).unwrap();
    let ledger = UploadLedger::new("org/cache".into(), host.clone(), UtcDateTime::now()).unwrap();
    let mut markers = Vec::new();
    for source in [Some("Team/Workflow"), None] {
        let config = GhcrConfig {
            source_repository: source.map(|s| s.parse().unwrap()),
            ..Default::default()
        };
        let client = create_tokio_reqwest_client(
            &host,
            &"org/cache".parse().unwrap(),
            RegistryCredentials::anonymous(),
            true,
            config,
        )
        .unwrap();
        let layer = client.retention().write_ledger(&ledger).await.unwrap();
        let body = client
            .indexes()
            .prepare(&root, &layer, UtcDateTime::now())
            .await
            .unwrap();
        let manifest = body.manifest();
        let expected =
            source.map(|name| format!("https://github.com/{}", name.to_ascii_lowercase()));
        assert_eq!(
            manifest
                .annotations()
                .and_then(|notes| notes.get("org.opencontainers.image.source"))
                .map(String::as_str),
            expected.as_deref(),
        );
        markers.push(client.manifests().initial_marker_digest().unwrap());
    }
    assert_eq!(markers[0], markers[1]);
    for request in server.received_requests().await.unwrap() {
        assert!(request.url.path().starts_with("/v2/org/cache/nix-cache/"));
    }
}

#[tokio::test]
async fn inventory_keeps_its_request_budget_and_never_opens_an_upload_journal() {
    let dir = tempdir().unwrap();
    let journal = dir.path().join("uploads");
    let cache = dir.path().join("metadata");
    let config = GhcrConfig {
        metadata_cache_dir: Some(cache.clone()),
        upload_journal: Some(journal.clone()),
        ..Default::default()
    };
    let client = OciClient::with_reqwest_transport(
        "ghcr.io",
        &"org/cache".parse().unwrap(),
        RegistryCredentials::anonymous(),
        false,
        ReqwestTransport::inventory(1).unwrap(),
        config,
    )
    .unwrap();
    let bytes = Bytes::from_static(b"metadata");
    let digest = ContentDigest::from_bytes(&bytes);
    client
        .transport()
        .cache_metadata("entry", &digest, bytes)
        .await;
    assert_eq!(client.transport().remaining_requests(), Some(1));
    assert_eq!(client.transport().metadata_cache_stats().unwrap().stored, 1);
    assert!(cache.is_dir());
    assert!(!journal.exists());
}

#[test]
fn invalid_source_fails_before_opening_any_files() {
    let dir = tempdir().unwrap();
    let result = canonical_repository("org/repo/other").and_then(|source| {
        let config = GhcrConfig {
            source_repository: Some(source),
            upload_journal: Some(dir.path().join("uploads")),
            operations: Some(dir.path().join("operations")),
            ..Default::default()
        };
        create_tokio_reqwest_client(
            "ghcr.io",
            &"org/cache".parse().unwrap(),
            RegistryCredentials::anonymous(),
            true,
            config,
        )
    });
    assert!(matches!(result, Err(OciError::InvalidRepository { .. })));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}
