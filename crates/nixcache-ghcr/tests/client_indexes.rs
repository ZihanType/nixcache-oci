use nixcache_ghcr::{
    CacheIndexRoot, IndexEntry, MockRouterTransport, NUM_SHARDS, NarDigest, NarInfoMeta, OciClient,
    OciDescriptor, ShardDataPayload, ShardDescriptor, StoreHash, SystemArch,
};

fn descriptor_for_ledger() -> OciDescriptor {
    OciDescriptor {
        digest: format!("sha256:{}", "a".repeat(64)),
        size: 12,
        media_type: "application/vnd.nixcache.upload-ledger.v3+msgpack+zstd".into(),
        platform: None,
        annotations: None,
    }
}

#[tokio::test]
async fn sharded_root_and_shard_data_round_trip() {
    let client = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        "",
        true,
        MockRouterTransport::default(),
        Default::default(),
    )
    .unwrap();
    let hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
    let shard_id = hash.shard_id();
    let mut shard = ShardDataPayload::new(shard_id).unwrap();
    shard.entries.insert(
        hash,
        IndexEntry {
            manifest: None,
            name: "pkg".to_string(),
            system: Some(SystemArch::X86_64Linux),
            narinfo_meta: NarInfoMeta {
                store_path: "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-pkg".to_string(),
                nar_basename: "pkg.nar.xz".to_string(),
                nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .to_string(),
                ..Default::default()
            },
            nar_digest: NarDigest::new_sha256(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
            nar_size: 100,
            added: "2026-08-29T00:00:00Z".to_string(),
            ..Default::default()
        },
    );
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
    shard.entries.values_mut().next().unwrap().nar_size =
        client.limits().max_streamed_blob_bytes() + 1;
    assert!(client.indexes().push_shard_data(&shard).await.is_err());

    let mut root = CacheIndexRoot::new("test/repo", "ghcr.io");

    root.shards[usize::from(shard_id)] = descriptor;
    root.recalculate_merkle_root().unwrap();
    let indexes = client.indexes();
    let mut invalid = descriptor_for_ledger();
    invalid.digest = "invalid-ledger".into();
    assert!(
        indexes
            .commit("cache-index", &root, &invalid)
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
    let mut wrong_repo = root.clone();
    wrong_repo.repo = "test/other".into();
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
        "",
        true,
        MockRouterTransport::default(),
        Default::default(),
    )
    .unwrap();
    let mut root = CacheIndexRoot::new("test/repo", "ghcr.io");
    for shard in &mut root.shards {
        let id = shard.shard_id;
        *shard = ShardDescriptor::new(
            id,
            format!("sha256:{id:064x}"),
            10,
            20,
            1,
            format!("sha256:{:064x}", id + 1),
        )
        .unwrap();
    }
    root.recalculate_merkle_root().unwrap();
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
