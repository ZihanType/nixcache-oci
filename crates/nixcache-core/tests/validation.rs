use std::collections::HashMap;

use error2::Error2;
use nixcache_core::{
    BuildReceipt, CacheIndexRoot, Compression, CoreError, IndexEntry, IndexEntryFields, JobId,
    NarDigest, NarInfo, NarInfoField, NarInfoFields, NarInfoMeta, NarInfoParseError,
    OriginMetadata, RunAttempt, RunId, RunnerId, ShardDataPayload, StoreBasename, StoreHash,
    SystemArch, UploadLedger, json::from_str,
};
use serde_json::to_string;

const NIX_HASH: &str = "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0";
const OCI_HEX: &str = "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0";

fn store_hash() -> StoreHash {
    StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap()
}

fn meta(hash: &StoreHash, name: &str) -> NarInfoMeta {
    NarInfoMeta::from(NarInfoFields {
        store_path: format!("/nix/store/{hash}-{name}").parse().unwrap(),
        nar_basename: format!("{name}.nar.xz").parse().unwrap(),
        compression: Some(Compression::Xz),
        file_hash: Some(NIX_HASH.parse().unwrap()),
        file_size: Some(10.try_into().unwrap()),
        nar_hash: NIX_HASH.parse().unwrap(),
        references: Vec::new(),
        deriver: None,
        signatures: Vec::new(),
        ca: None,
    })
}

fn entry(hash: &StoreHash, name: &str) -> IndexEntry {
    IndexEntry::try_from(IndexEntryFields {
        manifest: None,
        name: name.to_string(),
        system: Some(SystemArch::X86_64Linux),
        narinfo_meta: meta(hash, name),
        nar_digest: NarDigest::new_sha256(OCI_HEX).unwrap(),
        nar_size: 20.try_into().unwrap(),
        added: "2026-09-11T00:00:00Z".parse().unwrap(),
        origin: Some(OriginMetadata {
            run_id: 1.try_into().unwrap(),
            run_attempt: 1.try_into().unwrap(),
            runner_id: "test".parse().unwrap(),
            job_id: "build".parse().unwrap(),
        }),
    })
    .unwrap()
}

#[test]
fn nar_digest_accepts_only_canonical_sha256() {
    assert!(NarDigest::parse(&format!("sha256:{OCI_HEX}")).is_ok());
    assert_eq!(
        NarDigest::parse(&format!("sha256:{}", OCI_HEX.to_ascii_uppercase()))
            .unwrap()
            .as_str(),
        format!("sha256:{OCI_HEX}")
    );
    for value in [
        format!("md5:{OCI_HEX}"),
        format!("foo:{OCI_HEX}"),
        format!(":{OCI_HEX}"),
        OCI_HEX.to_string(),
        "sha256:1111".to_string(),
        "sha256:gggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg".to_string(),
    ] {
        assert!(
            NarDigest::parse(&value).is_err(),
            "accepted invalid digest {value}"
        );
    }
    assert!(from_str::<NarDigest>(&format!("\"md5:{OCI_HEX}\"")).is_err());
}

#[test]
fn narinfo_validates_fields_before_building_metadata() {
    let valid = format!(
        "StorePath: /nix/store/{}-hello\nURL: https://cache.example/nar/hello.nar.xz\n\
         Compression: xz\nFileHash: {NIX_HASH}\nFileSize: 10\nNarHash: {NIX_HASH}\n\
         NarSize: 20\nReferences: /nix/store/{}-dep cccccccccccccccccccccccccccccccc-dep\n\
         Deriver: /nix/store/{}-hello.drv\nSig: test:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==\nSig: second:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==\n",
        store_hash(),
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    let parsed = NarInfo::parse(&valid).unwrap();
    assert_eq!(parsed.nar_basename(), "hello.nar.xz");
    assert_eq!(
        parsed.references,
        vec![
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-dep",
            "cccccccccccccccccccccccccccccccc-dep",
        ]
    );
    assert_eq!(
        parsed.deriver.as_deref(),
        Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello.drv")
    );
    assert_eq!(NarInfo::parse(&parsed.to_narinfo_string()).unwrap(), parsed);

    for invalid in [
        valid.replace("StorePath: /nix/store/", "StorePath: /tmp/store/"),
        valid.replace("URL: https://cache.example/nar/hello.nar.xz", "URL: nar/../hello"),
        valid.replace(&format!("NarHash: {NIX_HASH}"), "NarHash: sha256:short"),
        valid.replace("References: /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-dep cccccccccccccccccccccccccccccccc-dep",
            "References: invalid/reference"),
        valid.replace("NarSize: 20", "NarSize: 0"),
        format!("{valid}StorePath: /nix/store/{}-duplicate\n", store_hash()),
    ] {
        assert!(NarInfo::parse(&invalid).is_err(), "accepted invalid narinfo:\n{invalid}");
    }
    assert!(matches!(
        NarInfo::parse(&format!("{valid}NarSize: 20\n")),
        Err(NarInfoParseError::DuplicateField {
            field: NarInfoField::NarSize,
            ..
        })
    ));
    assert!(matches!(
        NarInfo::parse("StorePath /nix/store/foo"),
        Err(NarInfoParseError::MalformedLine { .. })
    ));
}

#[test]
fn nested_metadata_deserialization_is_strict() {
    let hash = store_hash();
    let value = to_string(&meta(&hash, "hello")).unwrap();
    assert!(from_str::<NarInfoMeta>(&value.replace(NIX_HASH, "sha256:short")).is_err());
    let value = to_string(&entry(&hash, "hello")).unwrap();
    let source = to_string(entry(&hash, "hello").origin().unwrap()).unwrap();
    let missing = value.replace(&source, "null");
    for invalid in [
        missing.clone(),
        value.replace(r#""nar_size":20"#, r#""nar_size":0"#),
        missing.replace(r#","origin":null"#, ""),
        missing.replace(r#""origin":null"#, r#""origin":{}"#),
        value.replace("x86_64-linux", "unknown"),
        value.replace("x86_64-linux", "unlisted"),
        value.replace(r#""name":"hello""#, r#""name":"other""#),
    ] {
        assert!(from_str::<IndexEntry>(&invalid).is_err(), "{invalid}");
    }
    let rebuilt = missing.replace(r#""system":"x86_64-linux""#, r#""system":null"#);
    assert!(from_str::<IndexEntry>(&rebuilt).is_err());
    let rebuilt = rebuilt.replacen(
        '{',
        &format!(r#"{{"manifest":{{"digest":"{NIX_HASH}","binding":"cache:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="}},"#),
        1,
    );
    let restored = from_str::<IndexEntry>(&rebuilt).unwrap();
    assert_eq!(restored.origin(), None);
    assert_eq!(restored.system(), None);
}

#[test]
fn construction_and_mutation_preserve_validated_fields() {
    let hash = store_hash();
    assert!(StoreBasename::parse("not-a-store-reference").is_err());
    use nixcache_core::NixSignature;
    let item = entry(&hash, "hello");
    let raw = to_string(&item).unwrap();
    assert!(from_str::<IndexEntry>(&raw.replace(r#""nar_size":20"#, r#""nar_size":0"#)).is_err());
    assert!(NixSignature::parse("cache:signature\nSig: injected").is_err());
    assert!(item.narinfo_meta.signatures.is_empty());
    let wrong = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsa").unwrap();
    assert!(
        ShardDataPayload::with_entries(hash.shard_id(), HashMap::from([(wrong, item)])).is_err()
    );
}

#[test]
fn ids_are_non_zero_and_platforms_are_known_at_all_boundaries() {
    assert!(RunId::try_from(0).is_err());
    assert!(RunAttempt::try_from(0).is_err());
    for raw in ["0", "-1", "18446744073709551616", "null", "1.0"] {
        assert!(from_str::<RunId>(raw).is_err());
        assert!(from_str::<RunAttempt>(raw).is_err());
        assert!(raw.parse::<RunAttempt>().is_err());
        assert!(raw.parse::<RunId>().is_err());
    }
    for bad in ["", " ", "a\nb", "\tjob", "job "] {
        assert!(JobId::try_from(bad).is_err());
        assert!(RunnerId::try_from(bad).is_err());
        let raw = to_string(bad).unwrap();
        assert!(from_str::<RunnerId>(&raw).is_err());
        assert!(from_str::<JobId>(&raw).is_err());
    }
    for arch in SystemArch::all() {
        let (os, cpu, variant) = arch.to_oci_platform_tuple();
        assert_eq!(SystemArch::from_oci(os, cpu, variant).unwrap(), arch);
        assert_eq!(arch.as_str().parse::<SystemArch>().unwrap(), arch);
    }
    assert!(from_str::<SystemArch>(r#""unknown""#).is_err());
}

#[test]
fn receipt_origin_is_complete_and_retains_its_original_attempt() {
    const RECEIPT: &str = r#"{"version":10,"system":"x86_64-linux","repo":"owner/repo","origin":{"run_id":42,"run_attempt":2,"runner_id":"runner-a","job_id":"build"},"timestamp":"2026-09-11T00:00:00Z","public_key":null,"outcomes":{},"active_gc_roots":[]}"#;
    let receipt: BuildReceipt = from_str(RECEIPT).unwrap();
    assert_eq!(to_string(&receipt).unwrap(), RECEIPT);
    let source = to_string(&receipt.origin).unwrap();
    assert_eq!(receipt.origin.run_attempt.get(), 2);
    for invalid in [
        RECEIPT.replace(r#""version":10"#, r#""version":9"#),
        RECEIPT.replace(&format!(r#""origin":{source},"#), ""),
        RECEIPT.replace(&source, "null"),
        RECEIPT.replace(r#""run_id":42,"#, ""),
        RECEIPT.replace(r#""run_attempt":2,"#, ""),
        RECEIPT.replace(r#""runner_id":"runner-a","#, ""),
        RECEIPT.replace(r#","job_id":"build""#, ""),
        RECEIPT.replace(r#""run_attempt":2"#, r#""run_attempt":0"#),
        RECEIPT.replace(r#""run_id":42"#, r#""run_id":null"#),
        RECEIPT.replace(r#""run_attempt":2"#, r#""run_attempt":2,"run_attempt":2"#),
    ] {
        assert!(from_str::<BuildReceipt>(&invalid).is_err(), "{invalid}");
    }
    assert!(from_str::<OriginMetadata>(&source.replace("runner-a", " ")).is_err());
}

#[test]
fn ledger_validation_applies_to_raw_input() {
    const LEDGER: &str = r#"{"version":3,"repo":"owner/cache","registry":"ghcr.io","updated":"2026-09-11T00:00:00Z","uploads":{},"manifests":{}}"#;
    let ledger = from_str::<UploadLedger>(LEDGER).unwrap();
    assert_eq!(to_string(&ledger).unwrap(), LEDGER);
    assert!(from_str::<UploadLedger>(&LEDGER.replace("2026-09-11T00:00:00Z", "bad")).is_err());
    assert!(from_str::<UploadLedger>(&LEDGER.replace("owner/cache", " ")).is_err());
    for host in [
        "",
        "GHCR.IO",
        "https://ghcr.io",
        "invalid",
        "127.0.0.1:0001",
    ] {
        assert!(from_str::<UploadLedger>(&LEDGER.replace("ghcr.io", host)).is_err());
        assert!(CacheIndexRoot::new("owner/cache", host).is_err());
    }
}

use nixcache_core::{IndexValidationLimits, LimitTarget};

struct Limits;

impl IndexValidationLimits for Limits {
    fn max_shard_entries(&self) -> u64 {
        1
    }

    fn max_uncompressed_bytes(&self) -> u64 {
        128
    }

    fn max_nar_size(&self) -> u64 {
        10
    }
}

#[test]
fn root_target_uses_the_canonical_repository() {
    let root = CacheIndexRoot::new("Team/Cache", "ghcr.io").unwrap();
    for name in ["Team/Cache", "team/cache"] {
        root.validate_for(&name.parse().unwrap(), &"ghcr.io".parse().unwrap(), &Limits)
            .unwrap();
    }
    assert!(
        root.validate_for(
            &"team/other".parse().unwrap(),
            &"ghcr.io".parse().unwrap(),
            &Limits
        )
        .is_err()
    );
}

#[test]
fn independent_validation_errors_keep_all_paths_and_limits() {
    let first = store_hash();
    let second = StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsa").unwrap();
    let id = first.shard_id();
    let payload = ShardDataPayload::with_entries(
        id,
        HashMap::from([
            (first.clone(), entry(&first, "one")),
            (second.clone(), entry(&second, "two")),
        ]),
    )
    .unwrap();
    let Err(CoreError::Validation { source: errors, .. }) = payload.validate_for(id, &Limits)
    else {
        panic!("两条路径及分片总数均应超出限制");
    };
    assert_eq!(errors.errors().len(), 3);
    for error in errors.errors() {
        assert!(
            error
                .backtrace()
                .error_message()
                .contains("nixcache-core/src/types.rs:")
        );
    }
    for name in ["one", "two"] {
        assert!(errors.errors().iter().any(|error| matches!(error, CoreError::LimitExceeded { target: LimitTarget::NarSize(path), limit: 10, actual: 20, .. }
            if path.ends_with(name))));
        assert!(errors.to_string().contains(name));
    }
}

#[test]
fn identity_text_preserves_large_ids_and_retry_timestamps_are_checked() {
    use nixcache_core::{BuildIdentity, FrozenAt, SnapshotRetry};

    let raw = r#"{"repo":"owner/repo","run_id":"18446744073709551615","run_attempt":"2","input_hash":"0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0","source_ref":null}"#;
    let identity = from_str::<BuildIdentity>(raw).unwrap();
    assert_eq!(identity.run_id.get(), u64::MAX);
    assert_eq!(to_string(&identity).unwrap(), raw);
    assert!(from_str::<BuildIdentity>(&raw.replace(OCI_HEX, "")).is_err());
    assert!(from_str::<BuildIdentity>(&raw.replace(r#""2""#, r#""0""#)).is_err());

    let raw =
        r#"{"run":"42","attempt":"3","round":"2","frozenAt":1735689600,"expiresAt":1735693200}"#;
    let retry = from_str::<SnapshotRetry>(raw).unwrap();
    assert_eq!(to_string(&retry).unwrap(), raw);
    assert!(FrozenAt::try_from(i64::MAX).is_err());
    assert!(from_str::<SnapshotRetry>(&raw.replace("1735693200", "1735689600")).is_err());
    assert!(from_str::<SnapshotRetry>(&raw.replace("1735689600", &i64::MAX.to_string())).is_err());
}

#[test]
fn store_references_have_one_canonical_basename_and_cannot_inject_fingerprint_fields() {
    use nixcache_core::StorePath;

    let hash = store_hash();
    for name in [
        "",
        ".",
        "..",
        "a;b",
        "a,b",
        "a:b",
        "a b",
        "a/b",
        "a\nb",
        &"x".repeat(212),
    ] {
        let basename = format!("{hash}-{name}");
        assert!(StoreBasename::parse(&basename).is_err(), "{basename}");
        assert!(StorePath::parse(&format!("/nix/store/{basename}")).is_err());
    }
    let name = "x".repeat(211);
    let path = StorePath::parse(&format!("/nix/store/{hash}-{name}")).unwrap();
    assert_eq!(path.basename().to_path(), path);
    assert_eq!(path.hash(), &hash);
    assert_eq!(path.name(), name);
    let mut fields = NarInfoFields::new(
        path,
        "archive.nar".parse().unwrap(),
        NIX_HASH.parse().unwrap(),
    );
    fields
        .references
        .push(format!("{hash}-dep").parse().unwrap());
    fields.deriver = Some(format!("{hash}-hello.drv").parse().unwrap());
    let meta = NarInfoMeta::from(fields);
    let raw = to_string(&meta).unwrap();
    let full = raw
        .replace(&format!("{hash}-dep"), &format!("/nix/store/{hash}-dep"))
        .replace(
            &format!("{hash}-hello.drv"),
            &format!("/nix/store/{hash}-hello.drv"),
        );
    assert_ne!(full, raw);
    assert_eq!(from_str::<NarInfoMeta>(&full).unwrap(), meta);
    for invalid in [
        raw.replace("hello.drv", "hello"),
        raw.replace("-dep", "-dep,bad"),
        raw.replace(r#""compression":null"#, r#""compression":"unknown""#),
        raw.replace(r#""ca":null"#, r#""ca":"fixed:\nwrong""#),
        raw.replace(r#""file_size":null"#, r#""file_size":0"#),
        raw.replace(r#""signatures":[]"#, r#""signatures":["cache:bad"]"#),
        raw.replacen('{', r#"{"new_field":1,"#, 1),
    ] {
        assert!(from_str::<NarInfoMeta>(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn normalized_digest_bytes_and_signed_text_remain_distinct() {
    use nixcache_core::{
        NixHash, ShardBlobDigest, ShardId, ShardMerkleHash, calculate_shard_id_from_str,
    };

    let upper = format!("sha256:{}", "AB".repeat(32));
    assert_eq!(NarDigest::parse(&upper).unwrap().bytes_sha256(), [0xab; 32]);
    assert!(ShardBlobDigest::parse(&upper).is_err());
    assert!(ShardMerkleHash::parse(&upper).is_err());
    let sri = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let hash = NixHash::parse(sri).unwrap();
    assert_eq!(hash.nix32(), "0".repeat(52));
    let hex = NixHash::parse(&format!("sha256:{}", "0".repeat(64))).unwrap();
    let base32 = NixHash::parse(&format!("sha256:{}", "0".repeat(52))).unwrap();
    assert_eq!(hash.canonical(), base32);
    assert_eq!(hex.canonical(), base32);
    assert_eq!(base32.canonical(), base32);
    assert_eq!(hash.as_str(), sri);
    assert!(NixHash::parse(&format!("sha256:+0{}", "0".repeat(62))).is_err());
    assert!(ShardId::try_from(32).is_err());
    for bad in ["", " 0", "0 ", "0junk", "!"] {
        assert!(calculate_shard_id_from_str(bad).is_err(), "{bad}");
    }
    for (cpu, variant) in [("amd64", "v7"), ("arm64", "v7"), ("armv7l", "v6")] {
        assert!(SystemArch::from_oci("linux", cpu, Some(variant)).is_err());
    }
}

#[test]
fn malformed_keys_signatures_and_target_names_are_rejected() {
    use nixcache_core::{NixSignature, PublicKey, Repository};

    assert_eq!(Repository::parse("Owner/Cache").unwrap(), "owner/cache");
    for target in [
        "", "no-owner", "o/", "/a", "o/..", "o/a/b", "o/ a", "own_er/a",
    ] {
        assert!(Repository::parse(target).is_err());
    }
    let mut item = entry(&store_hash(), "hello");
    for invalid in [
        "",
        "foo",
        ":",
        "signer:not-base64",
        "cache:AA==",
        "bad name:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    ] {
        assert!(PublicKey::parse(invalid).is_err());
        assert!(NixSignature::parse(invalid).is_err());
    }
    assert!(item.narinfo_meta.signatures.is_empty());
    let signature = format!("test:{}==", "A".repeat(86));
    item.add_signature(signature.parse().unwrap()).unwrap();
    assert_eq!(item.narinfo_meta.signatures[0], signature);
}

#[test]
fn snapshot_id_matches_the_frozen_bytes_and_keeps_its_own_type() {
    use nixcache_core::{BuildIdentity, SnapshotId};
    let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(SnapshotId::from_bytes(b"abc"), expected);
    assert_eq!(BuildIdentity::input_hash(b"abc"), expected);
    assert_ne!(
        SnapshotId::from_bytes(b"abc"),
        SnapshotId::from_bytes(b"abc\n")
    );
}

#[test]
fn typed_derivations_and_input_identities() {
    use nixcache_core::{DerivationName, DerivationPath, InputId, SourceRef};
    let base = format!("{}-pkg", store_hash());
    assert!(base.parse::<DerivationName>().is_err());
    assert!(
        format!("/nix/store/{base}")
            .parse::<DerivationPath>()
            .is_err()
    );
    let path: DerivationPath = format!("/nix/store/{base}.drv").parse().unwrap();
    assert_eq!(path.basename().as_str(), format!("{base}.drv"));
    for value in ["", "x\ty", "x\ry", " id", "id ", "a\u{0085}b"] {
        let encoded = to_string(value).unwrap();
        assert!(from_str::<InputId>(&encoded).is_err());
        assert!(from_str::<SourceRef>(&encoded).is_err());
    }
}
