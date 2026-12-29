use std::collections::HashMap;

use nixcache_core::{
    BuildReceipt, CoreError, EntryError, IndexEntry, IndexEntryFields, JobId, NarDigest, NarInfo,
    NarInfoFields, NarInfoMeta, NarInfoParseError, OriginMetadata, RunAttempt, RunId, RunnerId,
    ShardDataPayload, StoreHash, SystemArch, UploadLedger, json::from_str,
};
use serde_json::to_string;

const NIX_HASH: &str = "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0";
const OCI_HEX: &str = "0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0";

fn store_hash() -> StoreHash {
    StoreHash::parse("s66mzxpvicwk07gjbjfw9izjfa797vsw").unwrap()
}

fn meta(hash: &StoreHash, name: &str) -> NarInfoMeta {
    NarInfoMeta::try_from(NarInfoFields {
        store_path: format!("/nix/store/{hash}-{name}"),
        nar_basename: format!("{name}.nar.xz"),
        compression: Some("xz".to_string()),
        file_hash: Some(NIX_HASH.to_string()),
        file_size: Some(10),
        nar_hash: NIX_HASH.to_string(),
        references: Vec::new(),
        deriver: None,
        signatures: Vec::new(),
        ca: None,
    })
    .unwrap()
}

fn entry(hash: &StoreHash, name: &str) -> IndexEntry {
    IndexEntry::try_from(IndexEntryFields {
        manifest: None,
        name: name.to_string(),
        system: Some(SystemArch::X86_64Linux),
        narinfo_meta: meta(hash, name),
        nar_digest: NarDigest::new_sha256(OCI_HEX).unwrap(),
        nar_size: 20,
        added: "2026-09-11T00:00:00Z".to_string(),
        origin: None,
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
         Deriver: /nix/store/{}-hello.drv\nSig: test:one\nSig: test:two\n",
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
        Err(NarInfoParseError::DuplicateField("NarSize"))
    ));
    assert!(matches!(
        NarInfo::parse("StorePath /nix/store/foo"),
        Err(NarInfoParseError::MalformedLine(_))
    ));
}

#[test]
fn nested_metadata_deserialization_is_strict() {
    let hash = store_hash();
    let value = to_string(&meta(&hash, "hello")).unwrap();
    assert!(from_str::<NarInfoMeta>(&value.replace(NIX_HASH, "sha256:short")).is_err());
    let value = to_string(&entry(&hash, "hello")).unwrap();
    for invalid in [
        value.replace(r#""nar_size":20"#, r#""nar_size":0"#),
        value.replace(r#","origin":null"#, ""),
        value.replace(r#""origin":null"#, r#""origin":{}"#),
        value.replace("x86_64-linux", "unknown"),
        value.replace("x86_64-linux", "unlisted"),
        value.replace(r#""name":"hello""#, r#""name":"other""#),
    ] {
        assert!(from_str::<IndexEntry>(&invalid).is_err(), "{invalid}");
    }
    let rebuilt = value.replace(r#""system":"x86_64-linux""#, r#""system":null"#);
    assert!(from_str::<IndexEntry>(&rebuilt).is_err());
    let rebuilt = rebuilt.replacen(
        '{',
        &format!(r#"{{"manifest":{{"digest":"{NIX_HASH}","binding":"cache:proof"}},"#),
        1,
    );
    let restored = from_str::<IndexEntry>(&rebuilt).unwrap();
    assert_eq!(restored.origin, None);
    assert_eq!(restored.system, None);
}

#[test]
fn construction_and_mutation_preserve_validated_fields() {
    let hash = store_hash();
    let mut input = (*meta(&hash, "hello")).clone();
    input.references.push("not-a-store-reference".to_owned());
    assert!(matches!(
        NarInfoMeta::try_from(input),
        Err(CoreError::InvalidEntry {
            details: EntryError::Field {
                field: "References",
                ..
            }
        })
    ));
    let mut item = entry(&hash, "hello");
    let mut input = (*item).clone();
    input.nar_size = 0;
    assert!(IndexEntry::try_from(input).is_err());
    assert!(
        item.add_signature("cache:signature\nSig: injected".into())
            .is_err()
    );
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
    let mut draft = ledger.into_draft();
    draft.updated.clear();
    assert!(draft.finish().is_err());
}

#[test]
fn independent_validation_errors_keep_all_paths_and_limits() {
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
    let Err(CoreError::Validation(errors)) = payload.validate_for(id, &Limits) else {
        panic!("两条路径及分片总数均应超出限制");
    };
    assert_eq!(errors.errors().len(), 3);
    for name in ["one", "two"] {
        assert!(errors.errors().iter().any(|error| matches!(error,
            CoreError::LimitExceeded { target: LimitTarget::NarSize(path), limit: 10, actual: 20 }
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

    let raw = r#"{"run":"42","attempt":"3","round":"2","frozenAt":1735689600}"#;
    let retry = from_str::<SnapshotRetry>(raw).unwrap();
    assert_eq!(to_string(&retry).unwrap(), raw);
    assert!(FrozenAt::try_from(i64::MAX).is_err());
    assert!(from_str::<SnapshotRetry>(&raw.replace("1735689600", &i64::MAX.to_string())).is_err());
}
