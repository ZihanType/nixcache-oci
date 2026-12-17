pub mod bloom;
pub mod error;
pub mod filter;
pub mod lookup;
pub mod narinfo;
pub mod retention;
pub mod sharding;
pub mod timestamp;
pub mod types;

pub use bloom::{BloomFilter, FastBlockedBloomFilter, murmur3_x64_128};
pub use error::{BloomError, CoreError, NarInfoParseError, TypeError};
pub use filter::{
    CacheQueryResult, CacheSelector, CascadeMode, FilterPredicates, SelectionScope, SizeFilter,
    SortBy, SortOrder, TimeFilter, evaluate_cache_query, matches_pattern,
};
pub use lookup::{
    build_nar_lookup_map, extract_nar_basename, extract_store_hash, extract_store_hash_str,
};
pub use narinfo::NarInfo;
pub use retention::{NarArtifact, UploadLedger};
pub use sharding::{
    NIX_BASE32_ALPHABET, calculate_shard_id, calculate_shard_id_from_str, compute_merkle_root,
    compute_shard_merkle_hash, diff_shard_descriptors, nix_base32_char, nix_base32_val,
    partition_entries_by_shard, partition_hashes_by_shard, shard_id_to_prefix,
    shard_id_to_prefix_bytes,
};
pub use types::{
    BuildReceipt, BuildStats, CACHE_INDEX_VERSION, CacheIndexRoot, IndexEntry,
    IndexValidationLimits, NUM_SHARDS, NarDigest, NarInfoMeta, OriginMetadata, RECEIPT_VERSION,
    SCHEMA_VERSION_V9, ShardDataPayload, ShardDescriptor, StoreHash, SystemArch,
    validate_store_path,
};

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use sha2::{Digest, Sha256};

    use super::{
        BloomError, BloomFilter, BuildReceipt, BuildStats, CACHE_INDEX_VERSION, CacheIndexRoot,
        CacheQueryResult, CacheSelector, CascadeMode, CoreError, FastBlockedBloomFilter,
        FilterPredicates, IndexEntry, NIX_BASE32_ALPHABET, NUM_SHARDS, NarDigest, NarInfo,
        NarInfoMeta, NarInfoParseError, OriginMetadata, RECEIPT_VERSION, SCHEMA_VERSION_V9,
        SelectionScope, ShardDataPayload, ShardDescriptor, SizeFilter, StoreHash, SystemArch,
        TimeFilter, TypeError, build_nar_lookup_map, calculate_shard_id,
        calculate_shard_id_from_str, compute_merkle_root, compute_shard_merkle_hash,
        diff_shard_descriptors, evaluate_cache_query, extract_nar_basename, extract_store_hash,
        extract_store_hash_str, matches_pattern, nix_base32_char, nix_base32_val,
        partition_entries_by_shard, shard_id_to_prefix, timestamp,
    };

    fn test_digest(label: &str) -> NarDigest {
        let digest = Sha256::digest(label.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        NarDigest::new_sha256(&hex).expect("test digest must be valid")
    }

    #[test]
    fn test_strong_types_validation() {
        // Valid StoreHash (32 chars in nix base32)
        let hash_str = "s66mzxpvicwk07gjbjfw9izjfa797vsw";
        let store_hash = StoreHash::parse(hash_str).expect("Valid store hash");
        assert_eq!(store_hash.as_str(), hash_str);
        assert_eq!(format!("{}", store_hash), hash_str);

        // Invalid StoreHash (invalid char 'e' or wrong length)
        assert!(matches!(
            StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vse"),
            Err(TypeError::StoreHashInvalidChar {
                char: 'e',
                index: 31
            })
        ));
        assert!(matches!(
            StoreHash::parse("short"),
            Err(TypeError::StoreHashInvalidLength { actual: 5 })
        ));

        // Valid NarDigest
        let hex = "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0";
        let digest = NarDigest::new_sha256(hex).expect("Valid sha256 digest");
        assert_eq!(digest.as_str(), format!("sha256:{}", hex));

        let parsed_digest =
            NarDigest::parse(&format!("sha256:{}", hex)).expect("Valid digest parse");
        assert_eq!(digest, parsed_digest);

        // SystemArch display and parsing
        let arch = SystemArch::X86_64Linux;
        let arch_copy = arch; // Test Copy semantics
        assert_eq!(arch, arch_copy);
        assert_eq!(arch.as_str(), "x86_64-linux");
        assert_eq!(format!("{}", arch), "x86_64-linux");
        assert_eq!(SystemArch::from("x86_64-linux"), SystemArch::X86_64Linux);
        assert_eq!(SystemArch::from("custom-arch"), SystemArch::Unknown);

        // SystemArch VARIANTS and iteration
        assert!(SystemArch::VARIANTS.contains(&SystemArch::X86_64Linux));
        assert!(SystemArch::VARIANTS.contains(&SystemArch::Aarch64Linux));
        let all_systems: Vec<SystemArch> = SystemArch::all().collect();
        assert!(all_systems.contains(&SystemArch::X86_64Linux));
        assert!(!all_systems.contains(&SystemArch::Unknown));

        // SystemArch OCI platform mappings
        assert_eq!(arch.to_oci_platform_tuple(), ("linux", "amd64", None));
        assert_eq!(
            SystemArch::Aarch64Linux.to_oci_platform_tuple(),
            ("linux", "arm64", None)
        );
        assert_eq!(
            SystemArch::Aarch64Darwin.to_oci_platform_tuple(),
            ("darwin", "arm64", None)
        );
        assert_eq!(
            SystemArch::Armv7lLinux.to_oci_platform_tuple(),
            ("linux", "arm", Some("v7"))
        );
        assert_eq!(
            SystemArch::from_oci("linux", "amd64", None),
            SystemArch::X86_64Linux
        );
        assert_eq!(
            SystemArch::from_oci("linux", "arm64", None),
            SystemArch::Aarch64Linux
        );
        assert_eq!(
            SystemArch::from_oci("darwin", "arm64", None),
            SystemArch::Aarch64Darwin
        );
        assert_eq!(
            SystemArch::from_oci("linux", "arm", Some("v7")),
            SystemArch::Armv7lLinux
        );
        assert_eq!(
            SystemArch::from_oci("linux", "invalid_arch", None),
            SystemArch::Unknown
        );

        // SystemArch detect_current returns a known arch on supported platforms
        let detected = SystemArch::detect_current();
        assert!(detected.is_known());
    }

    #[test]
    fn test_narinfo_parse_and_serialize() {
        let content = r#"StorePath: /nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-hello-2.12.1
URL: nar/14j8s5vg8w80z5k86k6r00000000000000000000000.nar.xz
Compression: xz
FileSize: 51200
NarHash: sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0
NarSize: 204800
References: s66mzxpvicwk07gjbjfw9izjfa797vsw-hello-2.12.1 00000000000000000000000000000000-glibc-2.38
Deriver: a0000000000000000000000000000000-hello-2.12.1.drv
Sig: cache.nixos.org-1:abcd1234efgh5678
Sig: custom-cache:ijkl9012mnop3456
CA: fixed:sha256:0000000000000000000000000000000000000000000000000000000000000000
"#;

        let parsed = NarInfo::parse(content).expect("Failed to parse valid narinfo");
        assert_eq!(
            parsed.store_path,
            "/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-hello-2.12.1"
        );
        assert_eq!(
            parsed.nar_basename(),
            "14j8s5vg8w80z5k86k6r00000000000000000000000.nar.xz"
        );
        assert_eq!(parsed.compression, Some("xz".to_string()));
        assert_eq!(parsed.file_size, Some(51200));
        assert_eq!(parsed.nar_size, 204800);
        assert_eq!(parsed.references.len(), 2);
        assert_eq!(
            parsed.references[0],
            "s66mzxpvicwk07gjbjfw9izjfa797vsw-hello-2.12.1"
        );
        assert_eq!(
            parsed.references[1],
            "00000000000000000000000000000000-glibc-2.38"
        );
        assert_eq!(parsed.signatures.len(), 2);
        assert_eq!(
            parsed.deriver,
            Some("a0000000000000000000000000000000-hello-2.12.1.drv".to_string())
        );

        assert_eq!(
            parsed.store_hash(),
            Some(StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap())
        );

        let output_str = parsed.to_narinfo_string();
        let reparsed = NarInfo::parse(&output_str).expect("Failed to re-parse serialized narinfo");
        assert_eq!(parsed, reparsed);
    }

    #[test]
    fn test_lookup_utilities() {
        let store_path = "/nix/store/3x796g9h5m792k762f036n93w156n96q-my-app-1.0";
        assert_eq!(
            extract_store_hash(store_path),
            Some(StoreHash::parse("3x796g9h5m792k762f036n93w156n96q").unwrap())
        );
        assert_eq!(
            extract_store_hash_str(store_path),
            Some("3x796g9h5m792k762f036n93w156n96q")
        );

        assert_eq!(
            extract_nar_basename("URL: nar/my-package.nar.xz"),
            "my-package.nar.xz"
        );
        assert_eq!(
            extract_nar_basename("URL: https://example.com/nar/direct.nar.xz"),
            "direct.nar.xz"
        );
        assert_eq!(extract_nar_basename("nar/test.nar.xz"), "test.nar.xz");

        let hash1 = StoreHash::parse("blamgln5vwadzwndb4a5g4nmvcaxzcnx").unwrap();
        let hash2 = StoreHash::parse("g8f1kharg0fr38s1gqfik0a9ghf93qsi").unwrap();

        let mut entries = HashMap::new();
        entries.insert(
            hash1,
            IndexEntry {
                name: "pkg1".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta {
                    store_path: "/nix/store/hash1-pkg1".to_string(),
                    nar_basename: "pkg1.nar.xz".to_string(),
                    ..Default::default()
                },
                nar_digest: test_digest("blob1"),
                nar_size: 100,
                added: "2026-08-29T10:00:00Z".to_string(),
                origin: None,
            },
        );
        entries.insert(
            hash2,
            IndexEntry {
                name: "pkg2".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta {
                    store_path: "/nix/store/hash2-pkg2".to_string(),
                    nar_basename: "pkg2.nar.xz".to_string(),
                    ..Default::default()
                },
                nar_digest: test_digest("blob2"),
                nar_size: 200,
                added: "2026-08-29T10:00:00Z".to_string(),
                origin: None,
            },
        );

        let lookup = build_nar_lookup_map(&entries);
        assert_eq!(lookup.get("pkg1.nar.xz"), Some(&test_digest("blob1")));
        assert_eq!(lookup.get("pkg2.nar.xz"), Some(&test_digest("blob2")));
        assert_eq!(lookup.get("nonexistent.nar.xz"), None);
    }

    #[test]
    fn test_sharding_and_prefix_mapping() {
        assert_eq!(NIX_BASE32_ALPHABET.len(), 32);

        // Test all 32 alphabet characters mapping
        for (i, &byte) in NIX_BASE32_ALPHABET.iter().enumerate() {
            let val = nix_base32_val(byte).expect("Valid base32 char");
            assert_eq!(val as usize, i);
            let converted_byte = nix_base32_char(val).expect("Valid base32 val");
            assert_eq!(converted_byte, byte);
        }

        // Test invalid base32 characters: 'e', 'o', 't', 'u'
        assert!(nix_base32_val(b'e').is_err());
        assert!(nix_base32_val(b'o').is_err());
        assert!(nix_base32_val(b't').is_err());
        assert!(nix_base32_val(b'u').is_err());

        // Test all 1024 shards round-trip
        for shard_id in 0..1024u16 {
            let prefix = shard_id_to_prefix(shard_id);
            assert_eq!(prefix.len(), 2);
            let parsed_shard_id =
                calculate_shard_id_from_str(&prefix).expect("Valid prefix to shard_id");
            assert_eq!(parsed_shard_id, shard_id);
        }

        // Boundary cases
        assert_eq!(shard_id_to_prefix(0), "00");
        assert_eq!(shard_id_to_prefix(1), "01");
        assert_eq!(shard_id_to_prefix(1023), "zz");

        // Specific hash test: "s66mzxpvicwk07gjbjfw9izjfa797vsw"
        let hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let sid = calculate_shard_id(&hash);
        assert_eq!(sid, hash.shard_id());
        assert_eq!(shard_id_to_prefix(sid), "s6");

        // Partition test
        let mut entries = HashMap::new();
        let h1 = StoreHash::parse("00000000000000000000000000000001").unwrap();
        let h2 = StoreHash::parse("00000000000000000000000000000002").unwrap();
        let h3 = StoreHash::parse("s6000000000000000000000000000000").unwrap();

        entries.insert(h1.clone(), IndexEntry::default());
        entries.insert(h2.clone(), IndexEntry::default());
        entries.insert(h3.clone(), IndexEntry::default());

        let partitioned = partition_entries_by_shard(entries);
        assert_eq!(partitioned.get(&0).unwrap().len(), 2);
        assert_eq!(partitioned.get(&sid).unwrap().len(), 1);
    }

    #[test]
    fn test_fast_blocked_bloom_filter() {
        let mut filter =
            FastBlockedBloomFilter::new_with_defaults(100).expect("valid Bloom parameters");
        assert!(filter.is_empty());
        assert_eq!(filter.num_entries(), 0);

        let h1 = StoreHash::parse("00000000000000000000000000000001").unwrap();
        let h2 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let h3 = StoreHash::parse("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").unwrap();
        let non_existent = StoreHash::parse("ffffffffffffffffffffffffffffffff").unwrap();

        filter.insert(&h1).expect("valid Bloom insertion");
        filter.insert(&h2).expect("valid Bloom insertion");
        filter.insert(&h3).expect("valid Bloom insertion");

        assert_eq!(filter.num_entries(), 3);
        assert!(!filter.is_empty());

        // Zero false negatives
        assert!(filter.contains(&h1));
        assert!(filter.contains(&h2));
        assert!(filter.contains(&h3));
        assert!(!filter.contains(&non_existent));

        // Binary serialization & deserialization roundtrip
        let bytes = filter.to_bytes();
        assert_eq!(bytes.len() % 64, 0);

        let restored =
            FastBlockedBloomFilter::from_bytes(&bytes, filter.num_entries(), filter.num_hashes())
                .expect("Valid bloom bytes restore");

        assert_eq!(filter, restored);
        assert!(restored.contains(&h1));
        assert!(restored.contains(&h2));
        assert!(restored.contains(&h3));
        assert!(!restored.contains(&non_existent));

        // Large scale false positive rate test
        let mut large_filter =
            FastBlockedBloomFilter::new_with_defaults(2000).expect("valid Bloom parameters");
        let mut inserted_set = HashSet::new();

        for i in 0..2000 {
            let hash = StoreHash::parse(&format!("a{:031}", i)).unwrap();
            large_filter.insert(&hash).expect("valid Bloom insertion");
            inserted_set.insert(hash);
        }

        // Verify zero false negatives
        for hash in &inserted_set {
            assert!(large_filter.contains(hash));
        }

        // BloomFilter type alias test
        let mut alias_filter: BloomFilter =
            BloomFilter::new_with_defaults(10).expect("valid Bloom parameters");
        alias_filter.insert(&h1).expect("valid Bloom insertion");
        assert!(alias_filter.contains(&h1));

        // Test false positive rate on 5000 distinct items
        let mut false_positives = 0;
        let test_count = 5000;
        for i in 0..test_count {
            let probe_hash = StoreHash::parse(&format!("z{:031}", i)).unwrap();
            if !inserted_set.contains(&probe_hash) && large_filter.contains(&probe_hash) {
                false_positives += 1;
            }
        }

        let fpr = (false_positives as f64) / (test_count as f64);
        // Design specifies ~1% false positive rate (allow tolerance up to 2.5% in probabilistic sample)
        assert!(
            fpr < 0.025,
            "False positive rate too high: {} (fp: {})",
            fpr,
            false_positives
        );
    }

    #[test]
    fn test_merkle_tree_and_diffing() {
        let mut entries1 = HashMap::new();
        let h1 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        entries1.insert(
            h1.clone(),
            IndexEntry {
                name: "pkg1".to_string(),
                nar_size: 500,
                nar_digest: test_digest("digest1"),
                narinfo_meta: NarInfoMeta {
                    store_path: format!("/nix/store/{}-pkg1", h1),
                    nar_basename: "pkg1.nar.xz".to_string(),
                    nar_hash:
                        "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                            .to_string(),
                    ..Default::default()
                },
                added: "2026-08-29T00:00:00Z".to_string(),
                ..Default::default()
            },
        );

        let hash_a = compute_shard_merkle_hash(h1.shard_id(), &entries1).unwrap();
        let hash_b = compute_shard_merkle_hash(h1.shard_id(), &entries1).unwrap();
        assert_eq!(hash_a, hash_b, "Merkle hash must be deterministic");

        let empty_entries = HashMap::new();
        let empty_hash = compute_shard_merkle_hash(0, &empty_entries).unwrap();
        assert_eq!(
            empty_hash,
            ShardDataPayload::new(0)
                .unwrap()
                .compute_merkle_hash()
                .unwrap()
        );

        let mut shards1 = Vec::with_capacity(NUM_SHARDS);
        let mut shards2 = Vec::with_capacity(NUM_SHARDS);
        for id in 0..NUM_SHARDS {
            shards1.push(ShardDescriptor::empty(id as u16).unwrap());
            shards2.push(ShardDescriptor::empty(id as u16).unwrap());
        }

        let root1 = compute_merkle_root(&shards1).unwrap();
        let root2 = compute_merkle_root(&shards2).unwrap();
        assert_eq!(root1, root2);
        assert!(
            diff_shard_descriptors(&shards1, &shards2)
                .unwrap()
                .is_empty()
        );

        // Modify shard 42 in shards2
        shards2[42] = ShardDescriptor::new(
            42,
            "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            1,
            1,
            1,
            "sha256:2222222222222222222222222222222222222222222222222222222222222222",
        )
        .unwrap();

        let root2_changed = compute_merkle_root(&shards2).unwrap();
        assert_ne!(root1, root2_changed);

        let diff = diff_shard_descriptors(&shards1, &shards2).unwrap();
        assert_eq!(diff, vec![42]);
    }

    #[test]
    fn test_schema_v9_structures_and_serialization() {
        let mut root_index = CacheIndexRoot::new("owner/repo", "ghcr.io");
        assert_eq!(root_index.version, SCHEMA_VERSION_V9);
        assert_eq!(root_index.shards.len(), NUM_SHARDS);
        assert_eq!(root_index.total_entries(), 0);

        let h1 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();

        let target_shard = root_index.find_shard_mut(&h1).expect("Shard exists");
        target_shard.entry_count = 1;
        target_shard.blob_digest =
            "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_string();
        target_shard.compressed_size = 1024;
        target_shard.uncompressed_size = 4096;
        target_shard.merkle_hash =
            "sha256:2222222222222222222222222222222222222222222222222222222222222222".to_string();
        root_index.recalculate_merkle_root().unwrap();

        let json = serde_json::to_string(&root_index).expect("Serialize root index");
        let deserialized: CacheIndexRoot =
            serde_json::from_str(&json).expect("Deserialize root index");

        assert_eq!(deserialized.version, SCHEMA_VERSION_V9);
        assert_eq!(deserialized.total_entries(), 1);
        assert_eq!(deserialized.shards.len(), NUM_SHARDS);
        assert_eq!(deserialized.merkle_root, root_index.merkle_root);
        assert!(!deserialized.is_shard_empty(&h1));
        let h_empty = StoreHash::parse("00000000000000000000000000000001").unwrap();
        assert!(deserialized.is_shard_empty(&h_empty));

        // ShardDataPayload
        let mut payload = ShardDataPayload::new(838).unwrap();
        payload.entries.insert(
            h1.clone(),
            IndexEntry {
                name: "pkg1".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta {
                    store_path: format!("/nix/store/{}-pkg1", h1),
                    nar_basename: "pkg1.nar.xz".to_string(),
                    nar_hash:
                        "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                            .to_string(),
                    ..Default::default()
                },
                nar_digest: test_digest("payload"),
                nar_size: 100,
                added: "2026-08-29T00:00:00Z".to_string(),
                origin: None,
            },
        );
        let payload_json = serde_json::to_string(&payload).unwrap();
        let loaded_payload: ShardDataPayload = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(loaded_payload.version, SCHEMA_VERSION_V9);
        assert_eq!(loaded_payload.shard_id, 838);
        assert_eq!(loaded_payload.len(), 1);

        // BuildReceipt
        let receipt = BuildReceipt::new(
            SystemArch::X86_64Linux,
            "owner/repo".to_string(),
            "2026-08-29T10:00:00Z".to_string(),
            Some("pubkey".to_string()),
            HashMap::new(),
            vec![h1],
            BuildStats {
                discovered_outputs: 1,
                built_paths: 1,
                substituted_paths: 0,
                uploaded_blobs: 1,
                total_bytes_uploaded: 500,
            },
            Some(OriginMetadata {
                run_id: Some(12345),
                job_id: Some("job1".to_string()),
            }),
        )
        .expect("test receipt should be constructible");
        assert_eq!(receipt.version, RECEIPT_VERSION);
        assert_eq!(CACHE_INDEX_VERSION, SCHEMA_VERSION_V9);
    }

    #[test]
    fn test_pattern_wildcard_matching() {
        assert!(matches_pattern("*chromium*", "chromium-120.0"));
        assert!(matches_pattern(
            "*chromium*",
            "/nix/store/hash-chromium-120"
        ));
        assert!(matches_pattern("*-debug", "app-debug"));
        assert!(!matches_pattern("*-debug", "app-release"));
        assert!(matches_pattern("linux-6.1.*", "linux-6.1.100"));
        assert!(matches_pattern("libA", "libA.so"));
        assert!(matches_pattern("?", "a"));
        assert!(!matches_pattern("?", "ab"));
    }

    #[test]
    fn test_evaluate_cache_query_and_selector() {
        let hash1 = StoreHash::parse("blamgln5vwadzwndb4a5g4nmvcaxzcnx").unwrap();
        let hash2 = StoreHash::parse("g8f1kharg0fr38s1gqfik0a9ghf93qsi").unwrap();

        let mut entries = HashMap::new();
        entries.insert(
            hash1.clone(),
            IndexEntry {
                name: "rust-1.80".to_string(),
                system: Some(SystemArch::X86_64Linux),
                narinfo_meta: NarInfoMeta {
                    store_path: format!("/nix/store/{}-rust-1.80", hash1),
                    nar_basename: "rust-1.80.nar.xz".to_string(),
                    ..Default::default()
                },
                nar_digest: test_digest("blob-rust"),
                nar_size: 1000,
                added: "2026-08-29T10:00:00Z".to_string(),
                origin: None,
            },
        );
        entries.insert(
            hash2.clone(),
            IndexEntry {
                name: "llvm-18".to_string(),
                system: Some(SystemArch::Aarch64Linux),
                narinfo_meta: NarInfoMeta {
                    store_path: format!("/nix/store/{}-llvm-18", hash2),
                    nar_basename: "llvm-18.nar.xz".to_string(),
                    ..Default::default()
                },
                nar_digest: test_digest("blob-llvm"),
                nar_size: 2000,
                added: "2026-08-29T10:00:00Z".to_string(),
                origin: None,
            },
        );

        let selector = CacheSelector::filtered(FilterPredicates {
            patterns: vec!["*rust*".to_string()],
            ..Default::default()
        });
        let query_res: CacheQueryResult = evaluate_cache_query(&entries, &selector).unwrap();
        assert_eq!(query_res.matched_entries.len(), 1);
        assert_eq!(query_res.unmatched_entries.len(), 1);
        assert_eq!(query_res.matched_bytes, 1000);
        assert_eq!(query_res.unmatched_bytes, 2000);
        assert_eq!(query_res.final_matched_hashes, vec![hash1.clone()]);
    }

    #[test]
    fn test_selector_predicates_and_describe() {
        let mut hashes = HashSet::new();
        let hash = StoreHash::parse("w5dlwixh4m5l41m0wmd4w1x045544imh").unwrap();
        hashes.insert(hash);

        let mut systems = HashSet::new();
        systems.insert(SystemArch::X86_64Linux);

        let predicates = FilterPredicates {
            store_hashes: hashes,
            patterns: vec!["*foo*".to_string()],
            systems: systems.clone(),
            time_filter: Some(TimeFilter::Before(
                timestamp::parse("2026-08-01T00:00:00Z").unwrap(),
            )),
            size_filter: Some(SizeFilter::MinBytes(1024)),
            origin_jobs: HashSet::from(["job-ci".to_string()]),
            origin_runs: HashSet::from([9999]),
        };

        assert!(!predicates.is_empty());
        assert!(predicates.has_item_filters());

        let selector = CacheSelector::filtered(predicates).with_cascade(CascadeMode::Dependents);

        assert!(matches!(selector.scope, SelectionScope::Filtered(_)));

        let desc = selector.describe();
        assert!(desc.contains("hashes=[1 items]"));
        assert!(desc.contains("patterns=[*foo*]"));
        assert!(desc.contains("systems=[x86_64-linux]"));
        assert!(desc.contains("min_size=1024B"));
        assert!(desc.contains("cascade=dependents"));

        let all_sel = CacheSelector::all(systems);
        assert!(matches!(all_sel.scope, SelectionScope::All { .. }));
        let all_desc = all_sel.describe();
        assert!(all_desc.contains("all=true"));
        assert!(all_desc.contains("systems=[x86_64-linux]"));

        let none_sel = CacheSelector::none();
        assert_eq!(none_sel.scope, SelectionScope::None);
        assert_eq!(none_sel.describe(), "none=true");
    }

    #[test]
    fn structured_origin_filters_are_exact_and_round_trip() {
        let origin = OriginMetadata {
            run_id: Some(12),
            job_id: Some("job-a".to_string()),
        };
        let json = serde_json::to_string(&origin).expect("origin should serialize");
        assert_eq!(
            serde_json::from_str::<OriginMetadata>(&json).expect("origin should deserialize"),
            origin
        );
        assert!(
            serde_json::from_str::<OriginMetadata>(r#"{"run_id":null,"job_id":null}"#).is_err()
        );
        assert!(
            OriginMetadata {
                run_id: None,
                job_id: None,
            }
            .validate_structure()
            .is_err()
        );
        assert!(
            OriginMetadata {
                run_id: None,
                job_id: Some(String::new()),
            }
            .validate_structure()
            .is_err()
        );

        let hash_12 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let hash_112 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsa").unwrap();
        let make_entry = |hash: &StoreHash, origin: Option<OriginMetadata>| IndexEntry {
            name: "pkg".to_string(),
            system: Some(SystemArch::X86_64Linux),
            narinfo_meta: NarInfoMeta {
                store_path: format!("/nix/store/{hash}-pkg"),
                nar_basename: "pkg.nar.xz".to_string(),
                nar_hash: "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0"
                    .to_string(),
                ..Default::default()
            },
            nar_digest: test_digest("origin-filter"),
            nar_size: 100,
            added: "2026-09-11T00:00:00Z".to_string(),
            origin,
        };
        let entry_12 = make_entry(&hash_12, Some(origin.clone()));
        let entry_112 = make_entry(
            &hash_112,
            Some(OriginMetadata {
                run_id: Some(112),
                job_id: Some("job-a-extra".to_string()),
            }),
        );

        let run_filter = FilterPredicates {
            origin_runs: HashSet::from([12]),
            ..Default::default()
        };
        assert!(run_filter.evaluate_entry(&hash_12, &entry_12).is_some());
        assert!(run_filter.evaluate_entry(&hash_112, &entry_112).is_none());

        let job_filter = FilterPredicates {
            origin_jobs: HashSet::from(["job-a".to_string()]),
            ..Default::default()
        };
        assert!(job_filter.evaluate_entry(&hash_12, &entry_12).is_some());
        assert!(job_filter.evaluate_entry(&hash_112, &entry_112).is_none());

        let mut entry_without_origin = serde_json::to_value(&entry_12).unwrap();
        assert!(
            entry_without_origin
                .as_object_mut()
                .expect("entry serializes as an object")
                .remove("origin")
                .is_some()
        );
        assert!(serde_json::from_value::<IndexEntry>(entry_without_origin).is_err());

        let mismatch = BuildReceipt::new(
            SystemArch::X86_64Linux,
            "owner/repo".to_string(),
            "2026-09-11T00:00:00Z".to_string(),
            None,
            HashMap::from([(hash_12.clone(), IndexEntry::default())]),
            Vec::new(),
            BuildStats::default(),
            Some(origin),
        );
        assert!(matches!(
            mismatch,
            Err(CoreError::ReceiptOriginMismatch { .. })
        ));

        let receipt = BuildReceipt::new(
            SystemArch::X86_64Linux,
            "owner/repo".to_string(),
            "2026-09-11T00:00:00Z".to_string(),
            None,
            HashMap::new(),
            Vec::new(),
            BuildStats::default(),
            None,
        )
        .expect("empty receipt should be constructible");
        let mut old_receipt = serde_json::to_value(&receipt).expect("receipt should serialize");
        old_receipt["version"] = serde_json::Value::from(RECEIPT_VERSION - 1);
        assert!(serde_json::from_value::<BuildReceipt>(old_receipt).is_err());

        let mut receipt_without_origin = serde_json::to_value(&receipt).unwrap();
        receipt_without_origin
            .as_object_mut()
            .expect("receipt serializes as an object")
            .remove("origin");
        assert!(serde_json::from_value::<BuildReceipt>(receipt_without_origin).is_err());
    }

    #[test]
    fn test_core_error_conversions() {
        let type_err = TypeError::UnknownSystemArch {
            raw: "invalid".to_string(),
        };
        let core_type: CoreError = type_err.into();
        assert!(matches!(core_type, CoreError::Type(_)));

        let bloom_err = BloomError::InvalidHashCount {
            actual: 0,
            min: 1,
            max: FastBlockedBloomFilter::MAX_HASHES,
        };
        let core_bloom: CoreError = bloom_err.into();
        assert!(matches!(core_bloom, CoreError::Bloom(_)));

        let parse_err = NarInfoParseError::EmptyContent;
        let core_parse: CoreError = parse_err.into();
        assert!(matches!(core_parse, CoreError::NarInfoParse(_)));

        let json_err = CoreError::Json("test error".to_string());
        assert_eq!(
            format!("{}", json_err),
            "Serialization / Deserialization error: test error"
        );
    }
}
