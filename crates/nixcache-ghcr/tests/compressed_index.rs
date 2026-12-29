use nixcache_core::{
    CacheIndexRoot, IndexEntry, IndexEntryFields, NarDigest, NarInfoFields, NarInfoMeta,
    OriginMetadata, ShardDataPayload, ShardDescriptor, StoreHash, SystemArch, UploadLedger,
};
use nixcache_ghcr::RegistryCredentials;
use nixcache_ghcr::{IndexCodec, MockRouterTransport, OciClient, create_tokio_reqwest_client};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use time::UtcDateTime;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

fn compute_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let hash = hasher.finalize();
    format!(
        "sha256:{}",
        hash.iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>()
    )
}

fn sample_sharded_arch_index_data(system: SystemArch) -> (CacheIndexRoot, ShardDataPayload) {
    let hash_str = if system == SystemArch::X86_64Linux {
        "s66mzxpvicwk07gjbjfw9izjfa797vsw"
    } else {
        "s66mzxpvicwk07gjbjfw9izjfa797vsa"
    };
    let hash = StoreHash::parse(hash_str).unwrap();
    let entry = IndexEntry::try_from(IndexEntryFields {
        manifest: None,
        name: format!("pkg-{}", system.as_str()),
        system: Some(system),
        narinfo_meta: NarInfoMeta::try_from(NarInfoFields {
            store_path: format!("/nix/store/{hash}-pkg-{}", system.as_str()),
            nar_basename: format!("pkg-{}.nar.xz", system.as_str()),
            nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                .to_string(),
            ..Default::default()
        })
        .unwrap(),
        nar_digest: NarDigest::new_sha256(
            "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
        )
        .unwrap(),
        nar_size: 2048,
        added: "2026-08-29T12:00:00Z".to_string(),
        origin: Some(OriginMetadata {
            run_id: 42.try_into().unwrap(),
            run_attempt: 1.try_into().unwrap(),
            job_id: "ci-build".try_into().unwrap(),
            runner_id: "runner".try_into().unwrap(),
        }),
    })
    .unwrap();
    let shard_payload =
        ShardDataPayload::with_entries(hash.shard_id(), HashMap::from([(hash, entry)])).unwrap();
    let mut root_index = CacheIndexRoot::new("test/repo", "ghcr.io").unwrap();
    root_index
        .set_publication(
            root_index.generated.clone(),
            "cache.example.com-1:key123".into(),
        )
        .unwrap();

    (root_index, shard_payload)
}
#[tokio::test]
async fn test_get_shard_data_roundtrip() {
    let server = MockServer::start().await;
    let host = server.address().to_string();

    let (_root_data, shard_payload) = sample_sharded_arch_index_data(SystemArch::X86_64Linux);
    let shard_bytes = IndexCodec::encode_zstd(&shard_payload, 3).unwrap();
    let shard_digest = compute_sha256(&shard_bytes);

    Mock::given(method("HEAD"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(202).insert_header("Location", "/upload"))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/upload"))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header("Docker-Content-Digest", shard_digest.as_str()),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(format!(
            "/v2/test/repo/nix-cache/blobs/{}",
            shard_digest
        )))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(shard_bytes.to_vec()))
        .mount(&server)
        .await;

    let client = create_tokio_reqwest_client(
        &host,
        "test/repo",
        RegistryCredentials::new("token123").unwrap(),
        true,
        Default::default(),
    )
    .unwrap();

    let (pushed_digest, comp_size, uncomp_size) = client
        .indexes()
        .push_shard_data(&shard_payload)
        .await
        .unwrap();
    assert_eq!(pushed_digest, shard_digest);
    assert_eq!(comp_size, shard_bytes.len() as u64);

    let retrieved_shard = client
        .indexes()
        .get_shard_data(
            &ShardDescriptor::new(
                shard_payload.shard_id,
                &shard_digest,
                comp_size,
                uncomp_size,
                shard_payload.len(),
                shard_payload.compute_merkle_hash().unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(retrieved_shard.shard_id, shard_payload.shard_id);
    assert_eq!(retrieved_shard.entries.len(), 1);
}

#[tokio::test]
async fn global_manifest_commits_all_shards_and_rejects_mismatched_layers() {
    let oci = OciClient::with_transport(
        "ghcr.io",
        "test/repo",
        RegistryCredentials::anonymous(),
        true,
        MockRouterTransport::default(),
        Default::default(),
    )
    .unwrap();
    let (mut root, shard) = sample_sharded_arch_index_data(SystemArch::X86_64Linux);
    let client = oci.indexes();
    let (digest, size, raw) = client.push_shard_data(&shard).await.unwrap();
    let descriptor = ShardDescriptor::new(
        shard.shard_id,
        &digest,
        size,
        raw,
        shard.len(),
        shard.compute_merkle_hash().unwrap(),
    )
    .unwrap();
    root.replace_shard(descriptor).unwrap();
    let ledger =
        UploadLedger::new("test/repo".into(), "ghcr.io".into(), UtcDateTime::now()).unwrap();
    let layer = oci.retention().write_ledger(&ledger).await.unwrap();
    client.commit("cache-index", &root, &layer).await.unwrap();
    let (loaded, _) = client
        .get_sharded_root("cache-index")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded, root);
    let (mut manifest, _) = client
        .get_image_manifest("cache-index")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(manifest.layers.len(), 3);
    // 当前索引只接受已声明的字段。直接给编码器传入额外字段模拟不受信输入。
    #[derive(Serialize)]
    struct ExtraField<'a> {
        #[serde(flatten)]
        root: &'a CacheIndexRoot,
        last_promoted_run: Option<u64>,
    }
    for last_promoted_run in [None, Some(42)] {
        let fields = ExtraField {
            root: &root,
            last_promoted_run,
        };
        let (digest, size, _) = oci.blobs().push_zstd_metadata(&fields).await.unwrap();
        let mut candidate = manifest.clone();
        candidate.layers[0].digest = digest;
        candidate.layers[0].size = size;
        assert!(
            client
                .decode_root_manifest(&candidate, "cache-index")
                .await
                .is_err()
        );
    }
    let shard_layer = manifest.layers.pop().unwrap();
    assert!(
        client
            .decode_root_manifest(&manifest, "cache-index")
            .await
            .is_err()
    );
    manifest.layers.push(shard_layer);
    manifest.layers[0].media_type = "application/json".to_owned().try_into().unwrap();
    assert!(
        client
            .decode_root_manifest(&manifest, "cache-index")
            .await
            .is_err()
    );
}
