//! 样本使用一次性的测试密钥签名。回执原文有缩进和末尾换行，不能靠重编码核对摘要。
//! 同一路径的两种压缩表示各有独立的路径清单绑定，生产清单只模拟层描述符。
use std::sync::Arc;

use nixcache_core::{
    IndexEntry, PathOutcome, SnapshotId, UploadLedger,
    json::{JsonError, from_slice},
    retention::ManagedArchive,
    timestamp::{self, seconds_z},
};
use nixcache_ghcr::{MockRouterTransport, RegistryCredentials, error::oci_error};
use serde_json::{to_string, to_vec};
use time::Duration;

use super::*;
use crate::{
    BuilderError,
    production::LinkedIndex,
    round::rejection::{read_error, receipt_failure},
    validation::ProductionError,
};

const RAW: &str = include_str!("receipt.json");
const INDEX: &str = include_str!("manifest.json");
const SELECTED: &str = include_str!("selected.json");
const SYSTEM: SystemArch = SystemArch::X86_64Linux;
const OTHER: SystemArch = SystemArch::Aarch64Darwin;
const REPO: &str = "owner/cache";
const STAMP: &str = "2026-01-01T00:00:00Z";
const DIGEST: &str = "sha256:51942328ae1e6064448471eb2da730dfd0ad4bf371f8b4d2e535318d5fa23e0f";

fn attempt(n: u64) -> RunAttempt {
    n.try_into().unwrap()
}

fn inputs() -> Inputs {
    let submission: Submission = from_str(RAW).unwrap();
    Inputs {
        run_id: Some(submission.receipt.origin.run_id),
        run_attempt: Some(attempt(2)),
        public_key: Some(submission.key.clone()),
        ..Default::default()
    }
}

#[derive(Serialize)]
struct PreparedSample {
    previous: ContentDigest,
    body: String,
    digest: ContentDigest,
    frozen_at: i64,
    selected: BTreeMap<StoreHash, IndexEntry>,
    changed: Vec<StoreHash>,
}

fn sample(at: UtcDateTime) -> PreparedSample {
    let body = INDEX.replace(STAMP, &seconds_z(at));
    PreparedSample {
        previous: ContentDigest::from_bytes(b"previous"),
        digest: ContentDigest::from_bytes(body.as_bytes()),
        body,
        frozen_at: at.unix_timestamp(),
        selected: from_str(SELECTED).unwrap(),
        changed: vec![StoreHash::parse(&"1".repeat(32)).unwrap()],
    }
}

fn draft(at: UtcDateTime) -> PlanDraft {
    let body = RAW.replace(STAMP, &seconds_z(at));
    PlanDraft {
        prepared: from_slice(&to_vec(&sample(at)).unwrap()).unwrap(),
        round: RoundDraft {
            repo: REPO.parse().unwrap(),
            run: 7.try_into().unwrap(),
            attempt: attempt(1).into(),
            input: "sample".parse().unwrap(),
            receipts: BTreeMap::from([(SYSTEM, FrozenReceipt::parse(attempt(1), body).unwrap())]),
            rejected: BTreeMap::new(),
        },
        expected: BTreeSet::from([SYSTEM]),
        selection: BTreeMap::from([(SYSTEM, attempt(1))]),
        publisher: attempt(1),
        level: Level::Incremental,
        expires_at: ExpiresAt::after(at, NonZeroU32::new(24).unwrap()).unwrap(),
        source_ref: None,
        official: BTreeMap::new(),
    }
}

#[test]
fn local_capture_writes_the_consumed_receipt_verbatim() {
    use std::fs;

    use tempfile::tempdir;

    use crate::sample::CaptureOutput;

    let dir = tempdir().unwrap();
    let path = dir.path().join("receipt.json");
    let view = ReceiptView::parse(RAW.as_bytes()).unwrap();
    CaptureOutput::Local(path.clone())
        .save(dir.path(), &inputs(), &view)
        .unwrap();
    assert_eq!(fs::read(path).unwrap(), RAW.as_bytes());
}

#[test]
fn frozen_receipt_preserves_original_bytes_and_source() {
    let receipt = FrozenReceipt::parse(attempt(1), RAW.into()).unwrap();
    assert_eq!(receipt.digest.as_str(), DIGEST);
    let text = to_string(&receipt).unwrap();
    let read: FrozenReceipt = from_str(&text).unwrap();
    assert_eq!(read.body, RAW);
    assert_eq!(read.submission.receipt, receipt.submission.receipt);
    assert!(
        from_str::<FrozenReceipt>(
            &text.replace(DIGEST, &ContentDigest::from_bytes(b"other").to_string())
        )
        .is_err()
    );
    assert!(FrozenReceipt::parse(attempt(2), RAW.into()).is_err());
    for invalid in [
        RAW.replacen('{', r#"{"unknown":null,"#, 1),
        RAW.replace(r#""capture": {"#, r#""capture": {"unknown":0,"#),
        RAW.replacen(r#""staged": true"#, r#""staged": false"#, 1),
    ] {
        assert_ne!(invalid, RAW);
        assert!(from_str::<Submission>(&invalid).is_err());
    }
}

#[test]
fn prepared_binds_bytes_previous_time_and_change_scope() {
    let now = UtcDateTime::now();
    let good = sample(now);
    let prepared: Prepared = from_slice(&to_vec(&good).unwrap()).unwrap();
    assert_eq!(prepared.body(), good.body);
    assert_eq!(prepared.digest(), &good.digest);
    for change in [
        |s: &mut PreparedSample| s.body.push(' '),
        |s: &mut PreparedSample| s.previous = s.digest.clone(),
        |s: &mut PreparedSample| s.frozen_at = s.frozen_at.checked_add(1).unwrap(),
        |s: &mut PreparedSample| s.frozen_at = i64::MAX,
        |s: &mut PreparedSample| s.changed.push(s.changed[0].clone()),
        |s: &mut PreparedSample| s.changed.push(StoreHash::parse(&"2".repeat(32)).unwrap()),
        |s: &mut PreparedSample| {
            s.body = "{}".into();
            s.digest = ContentDigest::from_bytes(s.body.as_bytes());
        },
    ] {
        let mut raw = sample(now);
        change(&mut raw);
        assert!(from_slice::<Prepared>(&to_vec(&raw).unwrap()).is_err());
    }
}

#[test]
fn snapshot_identity_covers_the_exact_plan_document() {
    let ctx = inputs();
    let session = Run::new(&ctx, Some(REPO.parse().unwrap()), None).unwrap();
    let plan = draft(UtcDateTime::now()).freeze(&session).unwrap();
    let mut bytes = plan.record().bytes().to_vec();
    let compact = SnapshotId::from_bytes(&bytes);
    bytes.push(b'\n');
    let input = PlanDocument::decode(&bytes)
        .unwrap()
        .bind(
            &session,
            attempt(1).into(),
            session.id().unwrap(),
            attempt(2),
            PlanUse::Snapshot,
        )
        .unwrap();
    assert_eq!(
        input.fields().snapshot_digest,
        SnapshotId::from_bytes(&bytes)
    );
    assert_ne!(input.fields().snapshot_digest, compact);
}

#[test]
fn selecting_existing_compression_does_not_rewrite_uploaded_outcome() {
    let ctx = inputs();
    let session = Run::new(&ctx, Some(REPO.parse().unwrap()), None).unwrap();
    let source = draft(UtcDateTime::now());
    let original = source.round.receipts[&SYSTEM].body.clone();
    let plan = source.freeze(&session).unwrap();
    let oci = OciClient::read_with_transport(
        "ghcr.io",
        &REPO.parse().unwrap(),
        RegistryCredentials::anonymous(),
        MockRouterTransport::new(),
        Default::default(),
    )
    .unwrap();
    let snapshot = restore_snapshot(
        &session,
        plan.record().bytes(),
        attempt(1).into(),
        session.id().unwrap(),
        attempt(2),
    )
    .unwrap();
    let hash = StoreHash::parse(&"0".repeat(32)).unwrap();
    let chosen = &snapshot.prepared().selected()[&hash];
    assert!(!snapshot.prepared().changed().contains(&hash));
    let submission = &snapshot.submissions()[0];
    let PathOutcome::Uploaded(uploaded) = &submission.receipt.outcomes[&hash] else {
        panic!("上传记录丢失");
    };
    assert_eq!(
        oci.paths().verify(uploaded, plan.key()).unwrap().hash(),
        &hash
    );
    assert_eq!(
        oci.paths().verify(chosen, plan.key()).unwrap().hash(),
        &hash
    );
    assert_ne!(uploaded.nar_digest, chosen.nar_digest);
    assert_eq!(uploaded.fingerprint(), chosen.fingerprint());
    assert!(submission.capture.private[&hash].staged);
    assert_eq!(&submission.key, plan.key());
    let read: Submission = from_slice(&to_vec(submission).unwrap()).unwrap();
    assert_eq!(read.receipt, submission.receipt);
    let decoded: PlanDraft = from_slice(plan.record().bytes()).unwrap();
    assert_eq!(decoded.round.receipts[&SYSTEM].body, original);
}

#[test]
fn sources_require_disjoint_exact_partition_and_fresh_current_receipt() {
    let ctx = inputs();
    let key = ctx.public_key().unwrap();
    let at = timestamp::parse(STAMP).unwrap();
    let mut draft = draft(at);
    let round = &mut draft.round;
    let systems = BTreeSet::from([SYSTEM, OTHER]);
    let selection = BTreeMap::from([(SYSTEM, attempt(1)), (OTHER, attempt(2))]);
    round.attempt = attempt(2).into();
    let check = |r: &RoundDraft, now| r.check_sources(&systems, &selection, key, now);
    assert!(check(round, at).is_err());
    let second = RAW
        .replace(SYSTEM.as_str(), OTHER.as_str())
        .replace(r#""run_attempt": 1"#, r#""run_attempt": 2"#)
        .replace(r#""attempt": 1"#, r#""attempt": 2"#);
    round
        .receipts
        .insert(OTHER, FrozenReceipt::parse(attempt(2), second).unwrap());
    assert_eq!(
        check(round, at.checked_add(Duration::hours(47)).unwrap())
            .unwrap()
            .0
            .len(),
        2
    );
    assert!(check(round, at.checked_add(Duration::days(2)).unwrap()).is_err());
    assert!(check(round, at.checked_sub(Duration::seconds(1)).unwrap()).is_err());
    assert!(
        round
            .check_sources(&draft.expected, &selection, key, at)
            .is_err()
    );
    round.rejected.insert(SYSTEM, Rejection::Isolated {});
    assert!(check(round, at).is_err());
    assert!(round.receipts.remove(&SYSTEM).is_some());
    assert_eq!(check(round, at).unwrap().0[&OTHER].0, attempt(2));
    round.input = "sample-other".parse().unwrap();
    assert!(check(round, at).is_err());
}

#[test]
fn ledger_must_contain_the_chosen_hash_even_when_counts_match() {
    let now = UtcDateTime::now();
    let sample = sample(now);
    let (hash, entry) = sample.selected.into_iter().next().unwrap();
    let mut ledger = UploadLedger::new(REPO.into(), "ghcr.io".into(), now)
        .unwrap()
        .into_draft();
    ledger.manifests.insert(
        entry.manifest.as_ref().unwrap().digest.clone(),
        ManagedArchive::try_new(
            entry.nar_digest.clone(),
            entry.narinfo_meta.file_size.unwrap().get(),
        )
        .unwrap(),
    );
    let oci = OciClient::read_with_transport(
        "ghcr.io",
        &REPO.parse().unwrap(),
        RegistryCredentials::anonymous(),
        MockRouterTransport::new(),
        Default::default(),
    )
    .unwrap();
    let entry = ExportedStorePath::verify(&oci, entry, inputs().public_key().unwrap()).unwrap();
    let entries = HashMap::from([(hash.clone(), Arc::new(entry))]);
    ledger.uploads.insert(
        StoreHash::parse(&"2".repeat(32)).unwrap(),
        ledger.updated.clone(),
    );
    assert!(matches!(
        LinkedIndex::seal(entries.clone(), ledger.clone()),
        Err(BuilderError::Production {
            source: ProductionError::MissingArchive { .. },
            ..
        })
    ));
    ledger.uploads.clear();
    ledger.uploads.insert(hash, ledger.updated.clone());
    assert!(LinkedIndex::seal(entries, ledger).is_ok());
}

#[test]
fn repeated_receipt_origin_is_rejected_before_selection() {
    for later in [1, 2] {
        let ctx = Inputs {
            expect_systems: Some("x86_64-linux".into()),
            receipt_attempts: Some(format!(r#"{{"x86_64-linux":1,"x86_64-linux":{later}}}"#)),
            ..Default::default()
        };
        assert!(matches!(
            selection(&ctx, 2.try_into().unwrap()),
            Err(WorkflowError::Decode {
                source: JsonError::DuplicateKey { .. },
                ..
            })
        ));
    }
}

#[test]
fn rejection_preserves_each_failed_request_and_rejects_impossible_reasons() {
    use reqwest::StatusCode;

    let (hash, entry) = sample(UtcDateTime::now())
        .selected
        .into_iter()
        .next()
        .unwrap();
    let digest = entry.nar_digest.clone();
    let causes = [
        oci_error::ManifestFetchFailed2 {
            status: StatusCode::FORBIDDEN,
        }
        .build()
        .context(read_error::Manifest2 { hash: hash.clone() }),
        oci_error::BlobDownloadFailed2 {
            status: StatusCode::GATEWAY_TIMEOUT,
        }
        .build()
        .context(read_error::Body2 {
            digest: digest.clone(),
        }),
        BodyMismatch::observe(digest, 10.try_into().unwrap(), 12)
            .unwrap()
            .context(read_error::BodySize2),
    ];
    let rejected = Rejection::Receipt {
        reason: ReadErrors::collect(causes.into_iter())
            .unwrap()
            .context(receipt_failure::ReadChecks2)
            .into(),
    };
    let encoded = to_string(&rejected).unwrap();
    let restored: Rejection = from_str(&encoded).unwrap();
    assert_eq!(to_string(&restored).unwrap(), encoded);
    let display = format!("{restored:?}");
    assert!(display.contains(hash.as_str()));
    assert!(display.contains(entry.nar_digest.as_str()));
    assert!(display.contains("403") && display.contains("504"));
    assert!(display.contains("10") && display.contains("12"));
    for invalid in [
        r#"{"kind":"receipt","category":"Window","detail":"other"}"#.into(),
        r#"{"kind":"isolated","reason":"expired"}"#.into(),
        r#"{"kind":"receipt","reason":{"decode":[]}}"#.into(),
        r#"{"kind":"receipt","reason":{"decode":["  "]}}"#.into(),
        r#"{"kind":"receipt","reason":{"readChecks":{"rest":[]}}}"#.into(),
        encoded.replace(r#""actual":12"#, r#""actual":10"#),
        encoded.replace(r#""actual":12"#, r#""actual":12,"unknown":null"#),
    ] {
        assert_ne!(invalid, encoded);
        assert!(from_str::<Rejection>(&invalid).is_err(), "{invalid}");
    }
}
