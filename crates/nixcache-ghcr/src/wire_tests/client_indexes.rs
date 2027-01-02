use std::collections::HashMap;

use nixcache_core::{
    IndexEntryFields, NarInfoFields, OriginMetadata, UploadLedger, json::from_str, widen,
};
use time::UtcDateTime;

use crate::{
    CacheIndexRoot, INDEX_TAG, IndexEntry, MockRouterTransport, NUM_SHARDS, NarDigest, NarInfoMeta,
    OciClient, OciDescriptor, OciError, RegistryCredentials, ShardDataPayload, ShardDescriptor,
    StoreHash, SystemArch, manifest::INITIAL_MARKER,
};

#[tokio::test]
async fn sharded_root_and_shard_data_round_trip() {
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        true,
        MockRouterTransport::default(),
        Default::default(),
    )
    .unwrap();
    let hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
    let shard_id = hash.shard_id();
    let shard = |nar_size: u64| {
        ShardDataPayload::with_entries(
            shard_id,
            HashMap::from([(
                hash.clone(),
                IndexEntry::try_from(IndexEntryFields {
                    manifest: None,
                    name: "pkg".to_string(),
                    system: Some(SystemArch::X86_64Linux),
                    narinfo_meta: NarInfoMeta::from(NarInfoFields::new(
                        "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-pkg"
                            .parse()
                            .unwrap(),
                        "pkg.nar.xz".parse().unwrap(),
                        "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                            .parse()
                            .unwrap(),
                    )),
                    nar_digest: NarDigest::new_sha256(
                        "0000000000000000000000000000000000000000000000000000000000000000",
                    )
                    .unwrap(),
                    nar_size: nar_size.try_into().unwrap(),
                    added: "2026-08-29T00:00:00Z".parse().unwrap(),
                    origin: Some(OriginMetadata {
                        run_id: 1.try_into().unwrap(),
                        run_attempt: 1.try_into().unwrap(),
                        runner_id: "test".parse().unwrap(),
                        job_id: "build".parse().unwrap(),
                    }),
                })
                .unwrap(),
            )]),
        )
        .unwrap()
    };
    let too_large = shard(
        client
            .limits()
            .max_streamed_blob_bytes()
            .checked_add(1)
            .unwrap(),
    );
    let shard = shard(100);
    let (shard_digest, compressed_size, uncompressed_size) =
        client.indexes().push_shard_data(&shard).await.unwrap();
    let descriptor = ShardDescriptor::new(
        shard_id,
        shard_digest,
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
    root.set_publication(
        root.generated.clone(),
        "cache:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
            .parse()
            .unwrap(),
    );
    root.replace_shard(descriptor).unwrap();
    let indexes = client.indexes();
    let raw = r#"{"digest":"invalid-ledger","mediaType":"application/vnd.nixcache.upload-ledger.v3+msgpack+zstd","size":12}"#;
    assert!(from_str::<OciDescriptor>(raw).is_err());
    let now = UtcDateTime::now();
    let ledger = UploadLedger::new("test/repo".into(), "ghcr.io".into(), now).unwrap();
    let uploaded = client.retention().write_ledger(&ledger).await.unwrap();
    assert!(
        indexes
            .get_sharded_root(&INDEX_TAG)
            .await
            .unwrap()
            .is_none()
    );
    client.manifests().write_initial_marker().await.unwrap();
    assert!(client.manifests().has_initial_marker().await.unwrap());
    assert!(indexes.get_sharded_root(&INITIAL_MARKER).await.is_err());
    let wrong_repo = CacheIndexRoot::new("test/other", "ghcr.io").unwrap();
    assert!(indexes.prepare(&wrong_repo, &uploaded, now).await.is_err());
}

#[tokio::test]
async fn all_shards_plus_root_and_ledger_fit_the_production_manifest() {
    let client = OciClient::with_transport(
        "ghcr.io",
        &"test/repo".parse().unwrap(),
        RegistryCredentials::anonymous(),
        true,
        MockRouterTransport::default(),
        Default::default(),
    )
    .unwrap();
    let mut root = CacheIndexRoot::new("test/repo", "ghcr.io").unwrap();
    root.set_publication(
        root.generated.clone(),
        "cache:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
            .parse()
            .unwrap(),
    );
    for id in 0..u16::try_from(NUM_SHARDS).expect("v10 分片数固定") {
        let descriptor = ShardDescriptor::new(
            id.try_into().unwrap(),
            format!("sha256:{id:064x}").parse().unwrap(),
            10,
            20,
            1,
            format!("sha256:{:064x}", id.checked_add(1).unwrap())
                .parse()
                .unwrap(),
        )
        .unwrap();
        root.replace_shard(descriptor).unwrap();
    }
    let indexes = client.indexes();
    let now = UtcDateTime::now();
    let ledger = UploadLedger::new("test/repo".into(), "ghcr.io".into(), now).unwrap();
    let uploaded = client.retention().write_ledger(&ledger).await.unwrap();
    let prepared = indexes.prepare(&root, &uploaded, now).await.unwrap();
    assert_eq!(
        prepared.manifest().layers().len(),
        NUM_SHARDS.checked_add(2).unwrap()
    );
    let restored = indexes
        .decode_root_manifest(&prepared, &INDEX_TAG)
        .await
        .unwrap();
    assert_eq!(restored.shards, root.shards);
    // 描述符符合结构和数量限制，引用的分片不存在，禁止更新标签。
    assert!(matches!(
        indexes.commit_prepared(&prepared).await,
        Err(OciError::BlobNotFound { .. })
    ));
    assert!(client.manifests().head(&INDEX_TAG).await.unwrap().is_none());
    let limits = client
        .limits()
        .clone()
        .with_max_manifest_layers(widen(NUM_SHARDS).checked_add(1).unwrap())
        .unwrap();
    assert!(
        prepared
            .manifest()
            .validate_for(&limits, INDEX_TAG.as_str())
            .is_err()
    );
}
