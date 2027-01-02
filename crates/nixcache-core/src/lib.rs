//! 构建输入、来源引用、普通存储路径和派生路径不能直接互换。
//! ```compile_fail
//! use nixcache_core::{InputId, SourceRef};
//! fn wrong(id: InputId) -> SourceRef { id }
//! ```
//! ```compile_fail
//! use nixcache_core::{DerivationPath, StorePath};
//! fn wrong(path: StorePath) -> DerivationPath { path }
//! ```
//!
//! 构建轮次不能与运行编号混用。
//! ```compile_fail
//! use nixcache_core::{RunAttempt, RunId};
//! let run = RunId::try_from(7).unwrap();
//! let attempt: RunAttempt = run;
//! ```
//!
//! 已验证的条目只允许受控修改。
//! ```compile_fail
//! use nixcache_core::IndexEntry;
//! fn invalidate(entry: &mut IndexEntry) { entry.nar_size = 0; }
//! ```
//!
//! 不能绕过回执来源一致性校验。
//! ```compile_fail
//! use nixcache_core::{BuildReceipt, RunAttempt};
//! fn retag(receipt: &mut BuildReceipt, attempt: RunAttempt) {
//!     receipt.origin.run_attempt = attempt;
//! }
//! ```
//!
//! 账本草稿不具备写入资格。
//! ```compile_fail
//! use nixcache_core::{UploadLedger, UploadLedgerDraft};
//! fn store(ledger: UploadLedgerDraft) -> UploadLedger { ledger }
//! ```
//!
//! 冻结轮次与验收尝试必须显式区分。
//! ```compile_fail
//! use nixcache_core::{BuildRound, RunAttempt};
//! fn round(attempt: RunAttempt) -> BuildRound { attempt }
//! ```
//!
//! 归档摘要、分片正文摘要和内容树摘要不能混用。
//! ```compile_fail
//! use nixcache_core::{ShardBlobDigest, ShardMerkleHash};
//! fn digest(hash: ShardMerkleHash) -> ShardBlobDigest { hash }
//! ```
//!
//! 引用基名不能替代完整路径。
//! ```compile_fail
//! use nixcache_core::{StorePath, StoreBasename};
//! fn reference(path: StorePath) -> StoreBasename { path }
//! ```
//!
//! 不允许把解析后的散列丢弃再返回原文。
//! ```compile_fail
//! #![deny(unused_must_use)]
//! use nixcache_core::{StoreHash, TypeError};
//! fn unchecked(input: &str) -> Result<&str, TypeError> {
//!     StoreHash::parse(input)?;
//!     Ok(input)
//! }
//! ```
//!
//! 渲染 narinfo 需要正大小。
//! ```compile_fail
//! use nixcache_core::NarInfoMeta;
//! fn render(meta: &NarInfoMeta) -> String { meta.render(0) }
//! ```
//!
//! 验签接口只接收已解析的公钥。
//! ```compile_fail
//! use nixcache_core::signature::verify_signature;
//! fn verify(raw: &str) -> bool { verify_signature(raw, "message", &[]).is_some() }
//! ```
pub mod error;
pub mod filter;
#[cfg(test)]
mod fixtures;
mod identity;
pub mod json;
pub mod lookup;
mod maps;
pub mod metadata;
pub mod narinfo;
pub mod output;
pub mod retention;
pub mod sharding;
pub mod signature;
pub mod timestamp;
pub mod types;
mod values;
pub use error::{
    CoreError, EntryError, IndexError, LedgerError, LimitTarget, NarInfoField, NarInfoParseError,
    ReceiptError, ShardError, TypeError, ValidationErrors,
};
pub use filter::{
    CacheQueryResult, CacheSelector, CascadeMode, Conditions, EmptyPattern, FilterPredicates,
    MatchReason, MatchReasons, Pattern, QueryReason, SelectionScope, SizeFilter, SizeRange, SortBy,
    SortOrder, TimeFilter, TimeRange, evaluate_cache_query, matches_pattern,
};
pub use identity::{
    BuildRound, InputId, JobId, OriginMetadata, RunAttempt, RunId, RunnerId, SourceRef,
};
pub use lookup::{
    build_nar_lookup_map, extract_nar_basename, extract_store_hash, extract_store_hash_str,
};
pub use metadata::{BuildIdentity, OfficialEvidence, OfficialEvidenceFields, SnapshotRetry};
pub use narinfo::NarInfo;
pub use retention::{ExpiresAt, FrozenAt, UploadLedger, UploadLedgerDraft};
pub use sharding::{
    NIX_BASE32_ALPHABET, ShardId, calculate_shard_id, calculate_shard_id_from_str,
    compute_merkle_root, compute_shard_merkle_hash, diff_shard_descriptors, nix_base32_char,
    nix_base32_val, partition_entries_by_shard, partition_hashes_by_shard, shard_id_to_prefix,
    shard_id_to_prefix_bytes,
};
pub use signature::ContentFingerprint;
pub use types::{
    BuildReceipt, CacheIndexRoot, IndexEntry, IndexEntryFields, IndexValidationLimits, NUM_SHARDS,
    NarBasename, NarDigest, NarInfoFields, NarInfoMeta, PathManifest, PathOutcome, RECEIPT_VERSION,
    SCHEMA_VERSION_V10, ShardDataPayload, ShardDescriptor, StoreHash, SystemArch,
    parse_store_hash_from_path,
};
pub use values::{
    Compression, ContentAddress, DerivationName, DerivationPath, InputHash, NixHash, NixSignature,
    PublicKey, RegistryHost, Repository, ShardBlobDigest, ShardMerkleHash, SnapshotId,
    StoreBasename, StorePath, Timestamp,
};

/// 本机长度写入 64 位协议字段。编译时排除指针比目标字段宽的平台，
/// 因此所有 usize 均可无损转换。反向和其他窄化转换仍须在调用处传错。
#[inline]
pub fn widen(length: usize) -> u64 {
    const { assert!(usize::BITS <= u64::BITS) }
    u64::try_from(length).expect("编译期已证明 usize 不宽于 u64")
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use error2::prelude::*;
    use sha2::{Digest, Sha256};

    use super::{
        BuildReceipt, CacheQueryResult, CacheSelector, CascadeMode, CoreError, FilterPredicates,
        IndexEntry, NarDigest, NarInfo, PathOutcome, RECEIPT_VERSION, RunId, SelectionScope,
        SizeFilter, StoreHash, SystemArch, TimeFilter, TypeError, build_nar_lookup_map,
        evaluate_cache_query, extract_nar_basename, extract_store_hash, extract_store_hash_str,
        fixtures::{fields, origin},
        matches_pattern, timestamp,
    };
    use crate::error::{core_error, nar_info_parse_error, type_error};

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
                index: 31,
                ..
            })
        ));
        assert!(matches!(
            StoreHash::parse("short"),
            Err(TypeError::StoreHashInvalidLength { actual: 5, .. })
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
        assert_eq!(
            SystemArch::try_from("x86_64-linux").unwrap(),
            SystemArch::X86_64Linux
        );
        assert!(SystemArch::try_from("custom-arch").is_err());

        // SystemArch VARIANTS and iteration
        assert!(SystemArch::VARIANTS.contains(&SystemArch::X86_64Linux));
        assert!(SystemArch::VARIANTS.contains(&SystemArch::Aarch64Linux));
        let all_systems: Vec<SystemArch> = SystemArch::all().collect();
        assert!(all_systems.contains(&SystemArch::X86_64Linux));
        assert_eq!(all_systems.len(), SystemArch::VARIANTS.len());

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
            SystemArch::from_oci("linux", "amd64", None).unwrap(),
            SystemArch::X86_64Linux
        );
        assert_eq!(
            SystemArch::from_oci("linux", "arm64", None).unwrap(),
            SystemArch::Aarch64Linux
        );
        assert_eq!(
            SystemArch::from_oci("darwin", "arm64", None).unwrap(),
            SystemArch::Aarch64Darwin
        );
        assert_eq!(
            SystemArch::from_oci("linux", "arm", Some("v7")).unwrap(),
            SystemArch::Armv7lLinux
        );
        assert!(SystemArch::from_oci("linux", "invalid_arch", None).is_err());

        // SystemArch detect_current returns a known arch on supported platforms
        let detected = SystemArch::detect_current();
        assert!(detected.is_ok());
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
Sig: cache.nixos.org-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==
Sig: custom-cache:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==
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
        assert_eq!(parsed.compression.as_deref(), Some("xz"));
        assert_eq!(parsed.file_size.unwrap().get(), 51200);
        assert_eq!(parsed.nar_size.get(), 204800);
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
            parsed.deriver.as_deref(),
            Some("a0000000000000000000000000000000-hello-2.12.1.drv")
        );

        assert_eq!(
            parsed.store_hash(),
            &StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap()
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
        for (hash, name, blob) in [(hash1, "pkg1", "blob1"), (hash2, "pkg2", "blob2")] {
            let mut input = fields(&hash, name);
            input.nar_digest = test_digest(blob);
            entries.insert(hash, IndexEntry::try_from(input).unwrap());
        }

        let lookup = build_nar_lookup_map(&entries);
        assert_eq!(lookup.get("pkg1.nar.xz"), Some(&test_digest("blob1")));
        assert_eq!(lookup.get("pkg2.nar.xz"), Some(&test_digest("blob2")));
        assert_eq!(lookup.get("nonexistent.nar.xz"), None);
    }

    #[test]
    fn build_receipt_has_the_current_version() {
        let h1 = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let receipt = BuildReceipt::new(
            SystemArch::X86_64Linux,
            "owner/repo".parse().unwrap(),
            "2026-08-29T10:00:00Z".parse().unwrap(),
            Some(
                "cache:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                    .parse()
                    .unwrap(),
            ),
            HashMap::from([(h1.clone(), PathOutcome::Reused)]),
            vec![h1],
            origin(12345, "job1"),
        )
        .expect("test receipt should be constructible");
        assert!(
            serde_json::to_string(&receipt)
                .unwrap()
                .starts_with(&format!("{{\"version\":{RECEIPT_VERSION},"))
        );
    }

    #[test]
    fn test_pattern_wildcard_matching() {
        assert!(matches_pattern(
            &"*chromium*".parse().unwrap(),
            "chromium-120.0"
        ));
        assert!(matches_pattern(
            &"*chromium*".parse().unwrap(),
            "/nix/store/hash-chromium-120"
        ));
        assert!(matches_pattern(&"*-debug".parse().unwrap(), "app-debug"));
        assert!(!matches_pattern(&"*-debug".parse().unwrap(), "app-release"));
        assert!(matches_pattern(
            &"linux-6.1.*".parse().unwrap(),
            "linux-6.1.100"
        ));
        assert!(matches_pattern(&"libA".parse().unwrap(), "libA.so"));
        assert!(matches_pattern(&"?".parse().unwrap(), "a"));
        assert!(!matches_pattern(&"?".parse().unwrap(), "ab"));
    }

    #[test]
    fn test_evaluate_cache_query_and_selector() {
        let hash1 = StoreHash::parse("blamgln5vwadzwndb4a5g4nmvcaxzcnx").unwrap();
        let hash2 = StoreHash::parse("g8f1kharg0fr38s1gqfik0a9ghf93qsi").unwrap();

        let mut entries = HashMap::new();
        for (hash, name, system, size) in [
            (&hash1, "rust-1.80", SystemArch::X86_64Linux, 1000),
            (&hash2, "llvm-18", SystemArch::Aarch64Linux, 2000),
        ] {
            let mut input = fields(hash, name);
            input.nar_size = size.try_into().unwrap();
            input.system = Some(system);
            entries.insert(hash.clone(), IndexEntry::try_from(input).unwrap());
        }

        let selector = CacheSelector::filtered(FilterPredicates {
            patterns: vec!["*rust*".parse().unwrap()],
            ..Default::default()
        });
        let query_res: CacheQueryResult = evaluate_cache_query(&entries, &selector).unwrap();
        assert_eq!(query_res.matched_entries().len(), 1);
        assert_eq!(query_res.unmatched_entries().len(), 1);
        assert_eq!(query_res.matched_bytes(), 1000);
        assert_eq!(query_res.unmatched_bytes(), 2000);
        assert_eq!(query_res.final_matched_hashes(), vec![hash1.clone()]);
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
            patterns: vec!["*foo*".parse().unwrap()],
            systems: systems.clone(),
            time_filter: Some(TimeFilter::Before(
                timestamp::parse("2026-08-01T00:00:00Z").unwrap(),
            )),
            size_filter: Some(SizeFilter::MinBytes(1024)),
            origin_jobs: HashSet::from(["job-ci".parse().unwrap()]),
            origin_runs: HashSet::from([RunId::try_from(9999).unwrap()]),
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
        let hash = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap();
        let source = origin(12, "job-a");
        let mut input = fields(&hash, "pkg");
        input.origin = Some(source.clone());
        let entry = IndexEntry::try_from(input.clone()).unwrap();
        input.origin = Some(origin(112, "job-a-extra"));
        let other = IndexEntry::try_from(input).unwrap();
        for predicates in [
            FilterPredicates {
                origin_runs: HashSet::from([source.run_id]),
                ..Default::default()
            },
            FilterPredicates {
                origin_jobs: HashSet::from([source.job_id.clone()]),
                ..Default::default()
            },
        ] {
            assert!(predicates.evaluate_entry(&hash, &entry).is_some());
            assert!(predicates.evaluate_entry(&hash, &other).is_none());
        }
        let mismatch = BuildReceipt::new(
            SystemArch::X86_64Linux,
            "owner/repo".parse().unwrap(),
            "2026-09-11T00:00:00Z".parse().unwrap(),
            None,
            HashMap::from([(hash, PathOutcome::Uploaded(Box::new(other)))]),
            Vec::new(),
            source,
        );
        assert!(matches!(
            mismatch,
            Err(CoreError::ReceiptOriginMismatch { .. })
        ));
    }

    #[test]
    fn test_core_error_conversions() {
        let type_err = type_error::UnknownSystemArch2 {
            raw: "invalid".to_string(),
        }
        .build();
        let core_type: CoreError = type_err.context(core_error::Type2);
        assert!(matches!(core_type, CoreError::Type { .. }));

        let parse_err = nar_info_parse_error::EmptyContent2.build();
        let core_parse: CoreError = parse_err.context(core_error::NarInfoParse2);
        assert!(matches!(core_parse, CoreError::NarInfoParse { .. }));
    }
}
