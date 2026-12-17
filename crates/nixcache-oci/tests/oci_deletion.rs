use std::collections::HashMap;

use bytes::Bytes;
use nixcache_core::{
    IndexEntry, NarDigest, NarInfoMeta, ShardDataPayload, ShardDescriptor,
    ShardedArchCacheIndexData, StoreHash, SystemArch,
};
use nixcache_oci::{CacheLayerMediaType, IndexCodec, MockRouterTransport, OciClient};
use sha2::{Digest, Sha256};

fn digest(body: &str) -> String {
    digest_bytes(body.as_bytes())
}

fn digest_bytes(body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body);
    let hash = hasher.finalize();
    format!(
        "sha256:{}",
        hash.iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

fn store_manifest(transport: &MockRouterTransport, reference: &str, body: &str) -> String {
    let manifest_digest = digest(body);
    let _ = transport.stored_manifests.upsert_sync(
        reference.to_string(),
        (Bytes::from(body.to_string()), manifest_digest.clone()),
    );
    let _ = transport.stored_manifests.upsert_sync(
        manifest_digest.clone(),
        (Bytes::from(body.to_string()), manifest_digest.clone()),
    );
    manifest_digest
}

#[tokio::test]
async fn ghcr_previews_complete_tag_reachable_graph() {
    let transport = MockRouterTransport::default();
    let manifest_one = r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:1111111111111111111111111111111111111111111111111111111111111111","size":2},"layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"sha256:2222222222222222222222222222222222222222222222222222222222222222","size":10}]}"#;
    let manifest_two = r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:3333333333333333333333333333333333333333333333333333333333333333","size":2},"layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"sha256:4444444444444444444444444444444444444444444444444444444444444444","size":10}]}"#;
    let child_one = store_manifest(&transport, "sha256:child-one", manifest_one);
    let child_two = store_manifest(&transport, "sha256:child-two", manifest_two);
    let index = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{}","size":{}}},{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{}","size":{}}},{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{}","size":{}}}]}}"#,
        child_one,
        manifest_one.len(),
        child_two,
        manifest_two.len(),
        child_one,
        manifest_one.len()
    );
    let index_digest = store_manifest(&transport, "cache-index", &index);
    let _ = transport.stored_manifests.upsert_sync(
        "run-1".to_string(),
        (Bytes::from(index.clone()), index_digest.clone()),
    );
    for blob in [
        "sha256:1111111111111111111111111111111111111111111111111111111111111111",
        "sha256:2222222222222222222222222222222222222222222222222222222222222222",
        "sha256:3333333333333333333333333333333333333333333333333333333333333333",
        "sha256:4444444444444444444444444444444444444444444444444444444444444444",
    ] {
        let _ = transport
            .stored_blobs
            .upsert_sync(blob.to_string(), Bytes::from_static(b"blob"));
    }

    let client = OciClient::with_transport(
        "ghcr.io",
        "myorg/repo",
        "",
        true,
        transport,
        Default::default(),
    )
    .unwrap();
    let summary = client.deletion().preview_package().await.unwrap();
    assert!(client.transport().delete_requests.is_empty());
    assert_eq!(summary.tags_discovered, 2);
    assert_eq!(summary.manifests_discovered, 3);
    assert_eq!(summary.blobs_discovered, 4);
}

#[tokio::test]
async fn ghcr_previews_root_shard_and_nar_blobs() {
    let transport = MockRouterTransport::default();
    let nar_digest =
        NarDigest::new_sha256("0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0")
            .unwrap();
    let store_hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
    let shard_id = store_hash.shard_id();
    let entry = IndexEntry {
        name: "pkg".to_string(),
        system: Some(SystemArch::X86_64Linux),
        narinfo_meta: NarInfoMeta {
            store_path: format!("/nix/store/{}-pkg", store_hash),
            nar_basename: "pkg.nar.xz".to_string(),
            nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                .to_string(),
            ..Default::default()
        },
        nar_digest: nar_digest.clone(),
        nar_size: 2048,
        added: "2026-08-29T00:00:00Z".to_string(),
        ..Default::default()
    };
    let shard_payload =
        ShardDataPayload::with_entries(shard_id, HashMap::from([(store_hash, entry)])).unwrap();
    let shard_bytes = IndexCodec::encode_zstd(&shard_payload, 3).unwrap();
    let shard_digest = digest_bytes(&shard_bytes);

    let mut root = ShardedArchCacheIndexData::new(SystemArch::X86_64Linux, "myorg/repo", "ghcr.io");
    root.shards[shard_id as usize] = ShardDescriptor::new(
        shard_id,
        &shard_digest,
        shard_bytes.len() as u64,
        serde_json::to_vec(&shard_payload).unwrap().len() as u64,
        shard_payload.len(),
        shard_payload.compute_merkle_hash().unwrap(),
    )
    .unwrap();
    root.recalculate_merkle_root().unwrap();
    let root_bytes = IndexCodec::encode_zstd(&root, 3).unwrap();
    let root_digest = digest_bytes(&root_bytes);
    let manifest_body = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a","size":2}},"layers":[{{"mediaType":"{}","digest":"{}","size":{}}}]}}"#,
        CacheLayerMediaType::ROOT_INDEX_V8_ZSTD,
        root_digest,
        root_bytes.len()
    );
    store_manifest(&transport, "cache-index", &manifest_body);

    for (digest, bytes) in [
        (root_digest, root_bytes),
        (shard_digest, shard_bytes),
        (nar_digest.to_string(), Bytes::from_static(b"nar")),
        (
            "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a".to_string(),
            Bytes::from_static(b"{}"),
        ),
    ] {
        let _ = transport.stored_blobs.upsert_sync(digest, bytes);
    }

    let client = OciClient::with_transport(
        "ghcr.io",
        "myorg/repo",
        "",
        true,
        transport,
        Default::default(),
    )
    .unwrap();
    let summary = client.deletion().preview_package().await.unwrap();
    assert!(client.transport().delete_requests.is_empty());
    assert_eq!(summary.tags_discovered, 1);
    assert_eq!(summary.manifests_discovered, 1);
    assert_eq!(summary.blobs_discovered, 4);
}

#[tokio::test]
async fn ghcr_previews_direct_shard_with_manifest_system_context() {
    let transport = MockRouterTransport::default();
    let nar_digest =
        NarDigest::new_sha256("1d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0")
            .unwrap();
    let store_hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
    let shard_id = store_hash.shard_id();
    let entry = IndexEntry {
        name: "pkg".to_string(),
        system: Some(SystemArch::X86_64Linux),
        narinfo_meta: NarInfoMeta {
            store_path: format!("/nix/store/{}-pkg", store_hash),
            nar_basename: "pkg.nar.xz".to_string(),
            nar_hash: "sha256:1d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                .to_string(),
            ..Default::default()
        },
        nar_digest: nar_digest.clone(),
        nar_size: 2048,
        added: "2026-08-29T00:00:00Z".to_string(),
        ..Default::default()
    };
    let shard_payload =
        ShardDataPayload::with_entries(shard_id, HashMap::from([(store_hash, entry)])).unwrap();
    let shard_bytes = IndexCodec::encode_zstd(&shard_payload, 3).unwrap();
    let shard_digest = digest_bytes(&shard_bytes);
    let config_digest = "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
    let manifest_body = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":2}},"layers":[{{"mediaType":"{}","digest":"{}","size":{}}}],"annotations":{{"org.nixos.nixcache.system":"x86_64-linux"}}}}"#,
        config_digest,
        CacheLayerMediaType::SHARD_DATA_V8_ZSTD,
        shard_digest,
        shard_bytes.len()
    );
    store_manifest(&transport, "cache-index", &manifest_body);

    for (digest, bytes) in [
        (shard_digest, shard_bytes),
        (nar_digest.to_string(), Bytes::from_static(b"nar")),
        (config_digest.to_string(), Bytes::from_static(b"{}")),
    ] {
        let _ = transport.stored_blobs.upsert_sync(digest, bytes);
    }

    let client = OciClient::with_transport(
        "ghcr.io",
        "myorg/repo",
        "",
        true,
        transport,
        Default::default(),
    )
    .unwrap();
    let summary = client.deletion().preview_package().await.unwrap();
    assert!(client.transport().delete_requests.is_empty());
    assert_eq!(summary.tags_discovered, 1);
    assert_eq!(summary.manifests_discovered, 1);
    assert_eq!(summary.blobs_discovered, 3);
}
