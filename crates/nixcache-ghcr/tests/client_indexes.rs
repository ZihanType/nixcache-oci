use nixcache_core::{IndexEntryFields, NarInfoFields, json::from_str};
use nixcache_ghcr::RegistryCredentials;
use nixcache_ghcr::{
    CacheIndexRoot, ContentDigest, DescriptorMediaType as Media, IndexEntry, MockRouterTransport,
    NUM_SHARDS, NarDigest, NarInfoMeta, OciClient, OciDescriptor, ShardDataPayload,
    ShardDescriptor, StoreHash, SystemArch,
};
use std::collections::HashMap;

fn descriptor_for_ledger() -> OciDescriptor {
    OciDescriptor {
        digest: ContentDigest::from_bytes(b"ledger"),
        size: 12,
        media_type: Media::Ledger,
        platform: None,
        annotations: None,
    }
}

#[tokio::test]
async fn sharded_root_and_shard_data_round_trip() {
    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        true,
        MockRouterTransport::default(),
        Default::default(),
    )
    .unwrap();
    let hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
    let shard_id = hash.shard_id();
    let shard = |nar_size| {
        ShardDataPayload::with_entries(shard_id,HashMap::from([(hash.clone(), IndexEntry::try_from(IndexEntryFields {
            manifest: None,
            name: "pkg".to_string(),
            system: Some(SystemArch::X86_64Linux),
            narinfo_meta: NarInfoMeta::try_from(NarInfoFields {
                store_path: "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-pkg".to_string(),
                nar_basename: "pkg.nar.xz".to_string(),
                nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .to_string(),
                ..Default::default()
            }).unwrap(),
            nar_digest: NarDigest::new_sha256(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
            nar_size,
            added: "2026-08-29T00:00:00Z".to_string(),
            origin:None,
        }).unwrap())])).unwrap()
    };
    let too_large = shard(client.limits().max_streamed_blob_bytes() + 1);
    let shard = shard(100);
    let (shard_digest, compressed_size, uncompressed_size) =
        client.indexes().push_shard_data(&shard).await.unwrap();
    let descriptor = ShardDescriptor::new(
        shard_id,
        shard_digest.clone(),
        compressed_size,
        uncompressed_size,
        shard.len(),
        shard.compute_merkle_hash().unwrap(),
    )
    .unwrap();
    let fetched_shard = client.indexes().get_shard_data(&descriptor).await.unwrap();
    assert_eq!(fetched_shard.shard_id, shard_id);
    assert_eq!(fetched_shard.entries.len(), 1);
    // 高压缩比的 NAR 仍需满足读端对原始大小的限制。
    assert!(client.indexes().push_shard_data(&too_large).await.is_err());
    let mut root = CacheIndexRoot::new("test/repo", "ghcr.io").unwrap();
    root.replace_shard(descriptor).unwrap();
    let indexes = client.indexes();
    let raw = r#"{"digest":"invalid-ledger","mediaType":"application/vnd.nixcache.upload-ledger.v3+msgpack+zstd","size":12}"#;
    assert!(from_str::<OciDescriptor>(raw).is_err());
    let mut wrong_layer = descriptor_for_ledger();
    wrong_layer.media_type = Media::Nar;
    assert!(
        indexes
            .commit("cache-index", &root, &wrong_layer)
            .await
            .is_err()
    );
    assert!(
        indexes
            .get_sharded_root("cache-index")
            .await
            .unwrap()
            .is_none()
    );
    client.manifests().write_initial_marker().await.unwrap();
    assert!(client.manifests().has_initial_marker().await.unwrap());
    assert!(
        indexes
            .get_sharded_root("nixcache-initialized")
            .await
            .is_err()
    );
    let wrong_repo = CacheIndexRoot::new("test/other", "ghcr.io").unwrap();
    assert!(
        indexes
            .commit("cache-index", &wrong_repo, &descriptor_for_ledger())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn all_shards_plus_root_and_ledger_fit_the_production_manifest() {
    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        true,
        MockRouterTransport::default(),
        Default::default(),
    )
    .unwrap();
    let mut root = CacheIndexRoot::new("test/repo", "ghcr.io").unwrap();
    for id in 0..NUM_SHARDS as u16 {
        let descriptor = ShardDescriptor::new(
            id,
            format!("sha256:{id:064x}"),
            10,
            20,
            1,
            format!("sha256:{:064x}", id + 1),
        )
        .unwrap();
        root.replace_shard(descriptor).unwrap();
    }
    let indexes = client.indexes();
    indexes
        .commit("cache-index", &root, &descriptor_for_ledger())
        .await
        .unwrap();
    let (mut manifest, _) = indexes
        .get_image_manifest("cache-index")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(manifest.layers.len(), NUM_SHARDS + 2);
    let restored = indexes
        .decode_root_manifest(&manifest, "cache-index")
        .await
        .unwrap();
    assert_eq!(restored.shards, root.shards);
    manifest.layers.push(descriptor_for_ledger());
    assert!(
        manifest
            .validate_for(client.limits(), "cache-index")
            .is_err()
    );
}
