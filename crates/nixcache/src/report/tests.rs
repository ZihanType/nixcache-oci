use nixcache_core::{json::from_str, timestamp};

use super::{
    input::{File, collect, parse},
    *,
};

fn at(day: i64) -> UtcDateTime {
    timestamp::parse("2026-11-30T16:01:00Z")
        .unwrap()
        .checked_add(Duration::days(day))
        .unwrap()
}

fn scope(day: i64, run: u64, mac: bool) -> String {
    let date = at(day).unix_timestamp();
    let hash = "d".repeat(64);
    let origin = format!(r#"{{"attempt":1,"digest":"sha256:{hash}"}}"#);
    let mut sources = format!(r#""x86_64-linux":{origin}"#);
    if mac {
        sources.push_str(&format!(r#","aarch64-darwin":{origin}"#));
    }
    format!(
        r#"{{"run":{run},"target":"team/cache","round":1,"snapshot":"{hash}","frozenAt":{date},"sources":{{{sources}}}}}"#
    )
}

// 分组和数值测试显式提供已清点的日期。真实清点及合并另作测试。
fn summarize(
    rows: Vec<Row>,
    kind: Kind,
    since: UtcDateTime,
    now: UtcDateTime,
    issues: Vec<Issue>,
) -> Result<Report, ReportError> {
    let offset = Duration::hours(8);
    let days = rows
        .iter()
        .map(|r| (local_day(r.at, offset).unwrap(), coverage::Status::Complete))
        .collect();
    summarize_covered(
        Coverage {
            days,
            offset_minutes: 480,
            min_complete_days: NonZeroU16::new(14),
        },
        rows,
        kind,
        since,
        now,
        issues,
    )
    .attach()
}

pub(super) fn row(day: i64, purpose: &str, paths: &str) -> Result<Row, ReportError> {
    let scope = scope(day, 23456789, false);
    let input = "a".repeat(64);
    let baseline = "b".repeat(64);
    let raw = format!(
        r#"{{
        "scope":{scope},"purpose":"{purpose}","missing":[],
        "platforms":[{{"system":"x86_64-linux","attempt":1,"input":"{input}","baseline":"{baseline}",
        "timing":{{"buildMs":1000,"finishMs":300,"uploadBytes":80,"overlapMs":50,"latencyMs":[200],"unknown":1}},
        "paths":[{paths}]}}]
    }}"#
    );
    parse(
        raw.as_bytes(),
        File::Observation,
        RunId::try_from(23456789).unwrap(),
        RunAttempt::try_from(1).unwrap(),
    )
}

fn item(id: usize, source: &str, role: &str, bytes: u64, covered: bool) -> String {
    format!(
        r#"{{"id":"{id:032}","role":"{role}","bytes":{bytes},"source":"{source}","covered":{covered},"refs":[]}}"#
    )
}

#[test]
fn weighted_groups_exclude_probe_and_local_but_keep_unknown() {
    let rows = [
        ("regular", "private", 10),
        ("prewarm", "local", 30),
        ("regular", "unknown", 30),
        ("regular", "other", 30),
    ]
    .map(|(purpose, source, bytes)| {
        let path = item(1, source, "build", bytes, true);
        let probe = item(2, "probe", "probe", 10, false);
        row(0, purpose, &format!("{path},{path},{probe}")).unwrap()
    });
    let report = summarize(rows.into(), Kind::Reuse, at(0), at(1), Vec::new()).unwrap();
    let all = report
        .reuse
        .iter()
        .find(|r| r.platform == Group::All && r.purpose == Group::All)
        .unwrap();
    assert_eq!(all.paths.counts.needed, 4);
    assert_eq!(all.paths.counts.added, 3);
    assert_eq!(all.bytes.counts.added, 70);
    assert_eq!(all.paths.counts.unknown, 1);
    assert_eq!(all.paths.counts.cached, 2);
    assert_eq!(report.start, "2026-12-01");
    let json = to_string(&report).unwrap();
    assert!(json.contains(r#""platform":"all","purpose":"all""#));
    assert!(!json.contains(&format!("{:032}", 1)));
}

#[test]
fn history_separates_sources_and_anonymizes_comparable_samples() {
    #[derive(Deserialize)]
    struct Example {
        source: Source,
        covered: bool,
    }
    let examples: Vec<Example> = from_str(include_str!("reuse-sample.json")).unwrap();
    let paths = examples
        .iter()
        .enumerate()
        .map(|(i, e)| {
            item(
                i,
                to_string(&e.source).unwrap().trim_matches('"'),
                "build",
                10,
                e.covered,
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let rows = (0..2).map(|_| row(0, "regular", &paths).unwrap()).collect();
    let data = summarize(rows, Kind::Overview, at(0), at(1), Vec::new()).unwrap();
    let counts = &data.reuse[0].paths.counts;
    assert_eq!(counts.private, 8);
    assert_eq!(counts.covered, 4);
    assert_eq!(counts.cross_runner, 2);
    assert_eq!(counts.rerun, 2);
    assert_eq!(counts.unknown, 4);
    assert_eq!(data.timing[0].latency_p50_ms, Some(200));
    assert_eq!(data.timing[1].cache_group, Some(1));
    let json = to_string(&data).unwrap();
    assert!(
        !json.contains(&"a".repeat(64))
            && !json.contains(&"b".repeat(64))
            && !json.contains("23456789")
    );
}

#[test]
fn unknown_is_valid_but_undefined_source_cannot_complete_fourteen_days() {
    for invalid in [false, true] {
        let jobs = (0..14)
            .map(|day| {
                let source = if invalid && day == 1 {
                    "private-undefined"
                } else {
                    "unknown"
                };
                (
                    File::Observation,
                    row(day, "regular", &item(1, source, "build", 10, false)),
                )
            })
            .collect();
        let mut issues = Vec::new();
        let rows = collect(jobs, &mut issues);
        let report = summarize(rows, Kind::Overview, at(0), at(14), issues).unwrap();
        if invalid {
            assert!(matches!(
                report.issues.as_slice(),
                [
                    Issue::Attachment { index: 2, .. },
                    Issue::Insufficient { .. }
                ]
            ));
            assert_eq!(report.timing.len(), 13);
            assert!(report.retention.is_empty());
            let json = to_string(&report).unwrap();
            assert!(json.contains("观测记录缺失"));
            assert!(!json.contains("private-undefined"));
        } else {
            assert!(report.issues.is_empty());
            assert_eq!(report.timing.len(), 14);
            assert_eq!(report.retention.len(), 4);
        }
    }
}

#[test]
fn duplicate_and_contradictory_fields_are_rejected() {
    let raw = item(1, "private", "build", 10, true);
    for bad in [
        raw.replace(r#""refs""#, r#""archive":null,"stored":null,"refs""#),
        raw.replace("\"covered\":true", "\"covered\":true,\"covered\":true"),
        raw.replace("\"build\"", "\"unsupported\""),
        raw.replace("\"build\"", "\"probe\""),
        raw.replace("\"refs\"", "\"stored\":1,\"refs\""),
        raw.replace("\"private\"", "null"),
        raw.replace("\"refs\"", "\"extra\":true,\"refs\""),
        raw.replace("\"bytes\":10", "\"bytes\":0"),
    ] {
        assert!(row(0, "regular", &bad).is_err());
    }
}

#[test]
fn uploads_sum_and_last_inventory_wins_without_mistaking_missing_for_zero() {
    let run = RunId::try_from(5).unwrap();
    let attempt = RunAttempt::try_from(2).unwrap();
    let rows=[
        (File::Upload,r#"{"measuredAt":"2026-12-01T00:20:00Z","uploads":{"bytes":10,"complete":true}}"#),
        (File::Upload,r#"{"measuredAt":"2026-12-01T00:30:00Z","uploads":{"bytes":5,"complete":false}}"#),
        (File::Inventory,r#"{"measuredAt":"2026-12-01T00:21:00Z","inventory":{"totalBytes":20,"complete":true}}"#),
        (File::Inventory,r#"{"measuredAt":"2026-12-01T00:20:00Z","inventory":{"totalBytes":22,"complete":true}}"#),
    ].map(|(file,raw)|parse(raw.as_bytes(),file,run,attempt).unwrap());
    let data = summarize(rows.into(), Kind::Uploads, at(0), at(1), Vec::new()).unwrap();
    assert_eq!(data.uploads[0].bytes, 15);
    assert!(!data.uploads[0].complete);
    assert_eq!(data.inventory[0].bytes, 20);
    assert!(matches!(data.issues.as_slice(), [Issue::Uploads { .. }]));
}

#[test]
fn comparable_hashes_must_be_canonical() {
    for value in [String::new(), "A".repeat(64), "0".repeat(63)] {
        assert!(InputHash::try_from(value.clone()).is_err());
        assert!(from_str::<BaselineHash>(&to_string(&value).unwrap()).is_err());
    }
}

#[test]
fn conflicting_paths_disqualify_the_attachment_in_either_order() {
    let a = item(1, "private", "build", 10, true);
    let b = item(1, "unknown", "build", 55, false);
    for paths in [format!("{a},{b}"), format!("{b},{a}")] {
        let jobs = (0..14)
            .map(|day| {
                (
                    File::Observation,
                    row(day, "regular", if day == 1 { &paths } else { &a }),
                )
            })
            .collect();
        let mut issues = Vec::new();
        let rows = collect(jobs, &mut issues);
        let report = summarize(rows, Kind::Overview, at(0), at(14), issues).unwrap();
        assert_eq!(report.timing.len(), 13);
        assert!(report.retention.is_empty());
        assert!(matches!(
            report.issues.as_slice(),
            [
                Issue::Attachment {
                    index: 2,
                    source: ReportError::ConflictingPath { .. },
                    ..
                },
                Issue::Insufficient { .. }
            ]
        ));
        assert!(!to_string(&report).unwrap().contains(&format!("{:032}", 1)));
    }
}

#[test]
fn deduplicates_only_within_a_platform_before_reuse_and_replay() {
    #[derive(Deserialize)]
    struct Totals {
        requests: u64,
    }
    let a = item(1, "private", "build", 10, true).replace(
        "\"refs\"",
        &format!(r#""archive":"sha256:{}","stored":8,"refs""#, "a".repeat(64)),
    );
    let platform = |name: &str| format!(r#"{{"system":"{name}","attempt":1,"paths":[{a},{a}]}}"#);
    let linux = platform("x86_64-linux");
    let mac = platform("aarch64-darwin");
    for (records, expected) in [(linux.clone(), 14_u64), (format!("{linux},{mac}"), 28)] {
        let rows=(0..14).map(|day|{
            let scope=scope(day,9,records.contains("darwin"));
            let raw=format!(r#"{{"scope":{scope},"purpose":"regular","missing":[],"platforms":[{records}]}}"#);
            parse(raw.as_bytes(),File::Observation,RunId::try_from(9).unwrap(),RunAttempt::try_from(1).unwrap()).unwrap()
        }).collect();
        let report = summarize(rows, Kind::Overview, at(0), at(14), vec![]).unwrap();
        let simulation: Totals = from_str(&to_string(&report.retention[0]).unwrap()).unwrap();
        let reuse = report
            .reuse
            .iter()
            .filter(|g| g.purpose == Group::All && g.platform == Group::All)
            .map(|g| g.paths.counts.needed)
            .try_fold(0u128, u128::checked_add)
            .unwrap();
        assert_eq!(reuse, u128::from(expected));
        assert_eq!(simulation.requests, expected);
    }
}

#[test]
fn ratios_preserve_missing_values_and_round_once_at_each_output() {
    let missing = ratio(0, 0).unwrap();
    assert_eq!(to_string(&missing).unwrap(), "null");
    assert_eq!(percent(missing), "缺失");
    let third = ratio(1, 3).unwrap();
    assert_eq!(percent(third), "33.3%");
    let json = to_string(&third).unwrap();
    assert_eq!(from_str::<f64>(&json).unwrap(), 33.333333333333336);
    assert_eq!(percent(ratio(1, 16).unwrap()), "6.2%");
    assert_eq!(percent(ratio(0, 1).unwrap()), "0.0%");
    assert_eq!(percent(ratio(u128::MAX, u128::MAX).unwrap()), "100.0%");
    assert!(matches!(
        ratio(u128::MAX, 1),
        Err(ReportError::PercentDigits { .. })
    ));
}

#[test]
fn json_percent_rounds_the_exact_ratio_at_the_f64_midpoint() {
    // 100 × (2^49 + 1) 在此精度下相邻浮点数间隔为 8，余 4 恰在中点。
    // 除以 2^127 保持中点。分母减一时，只有大整数除法的余数能区分两者。
    let n = (1_u128 << 49).checked_add(1).unwrap();
    let d = 1_u128 << 127;
    let even = 3.308_722_450_212_116_3e-22_f64;
    for (denominator, expected) in [
        (d.checked_add(1).unwrap(), even),
        (d, even),
        (d.checked_sub(1).unwrap(), even.next_up()),
    ] {
        let rate = ratio(n, denominator).unwrap().unwrap();
        assert_eq!(rate.value, expected);
        assert_eq!(percent(Some(rate)), "0.0%");
    }
}

#[test]
fn report_date_overflow_returns_an_error() {
    assert!(matches!(
        local_day(UtcDateTime::MAX, Duration::hours(8)),
        Err(ReportError::DateOverflow { .. })
    ));
}

#[test]
fn upload_totals_cannot_wrap_around() {
    let rows = [u128::MAX, 1].map(|bytes| Row {
        at: at(0),
        run: RunId::try_from(5).unwrap(),
        attempt: RunAttempt::try_from(2).unwrap(),
        record: Record::Uploads {
            bytes,
            complete: true,
        },
    });
    assert!(
        matches!(summarize(rows.into(), Kind::Uploads, at(0), at(1), Vec::new()), Err(ReportError::UploadOverflow { day, .. }) if day == "2026-12-01")
    );
}

use super::coverage::{Status, reconcile};
use crate::github::history::Candidate;

fn window(days: i64) -> Window {
    Window {
        since: at(0).checked_sub(Duration::minutes(1)).unwrap(),
        now: at(days),
        offset: Duration::hours(8),
        minimum: NonZeroU16::new(14),
    }
}
fn synthetic(
    day: i64,
    run: u64,
    platforms: &[&str],
    missing: &[&str],
    source: &str,
) -> (Row, Row, Candidate) {
    let scope = scope(day, run, platforms.len() > 1 || !missing.is_empty());
    let missing = to_string(missing).unwrap();
    let paths = item(1, source, "build", 10, true).replace(
        "\"refs\"",
        &format!(r#""archive":"sha256:{}","stored":8,"refs""#, "1".repeat(64)),
    );
    let platforms = platforms
        .iter()
        .map(|s| format!(r#"{{"attempt":1,"system":"{s}","paths":[{paths}]}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let bytes = format!(
        r#"{{"scope":{scope},"purpose":"regular","missing":{missing},"platforms":[{platforms}]}}"#
    );
    let run = RunId::try_from(run).unwrap();
    let attempt = RunAttempt::try_from(1).unwrap();
    let proof = parse(scope.as_bytes(), File::Publication, run, attempt).unwrap();
    let sample = parse(bytes.as_bytes(), File::Observation, run, attempt).unwrap();
    (
        proof,
        sample,
        Candidate {
            run,
            attempt,
            earliest: at(day),
            latest: at(day),
            possible: true,
        },
    )
}

#[test]
fn platforms_merge_only_when_authenticated_content_agrees() {
    let linux = ["x86_64-linux"];
    let mac = ["aarch64-darwin"];
    for reverse in [true, false] {
        for conflict in [true, false] {
            let (proof, a, job) = synthetic(0, 1, &linux, &mac, "built");
            let (_, b, _) = synthetic(0, 1, &mac, &linux, "private");
            let (_, c, _) = synthetic(
                0,
                1,
                &linux,
                &mac,
                if conflict { "unknown" } else { "built" },
            );
            let mut input = vec![proof, a, b, c];
            if reverse {
                input.reverse();
            }
            let mut issues = Vec::new();
            let (rows, coverage) =
                reconcile(input, Some(vec![job]), window(1), &mut issues).unwrap();
            if conflict {
                assert!(rows.is_empty());
                assert!(matches!(issues.as_slice(), [Issue::Round { .. }]));
                assert_eq!(coverage.days["2026-12-01"], Status::Conflict);
            } else {
                assert_eq!(rows.len(), 1);
                let Record::Observation(obs) = &rows[0].record else {
                    panic!()
                };
                assert!(obs.missing.is_empty());
                assert_eq!(obs.platforms.len(), 2);
                assert!(coverage.includes("2026-12-01"));
            }
        }
    }
}

#[test]
fn counts_days_by_publications_even_when_both_attachments_are_absent() {
    let mut rows = Vec::new();
    let mut jobs = Vec::new();
    for day in 0..=30 {
        if day == 5 {
            continue;
        }
        for sequence in 1..=if day == 8 { 12 } else { 1 } {
            let run = u64::try_from(day)
                .unwrap()
                .checked_mul(100)
                .unwrap()
                .checked_add(sequence)
                .unwrap();
            let (proof, sample, job) = synthetic(day, run, &["x86_64-linux"], &[], "private");
            jobs.push(job);
            if matches!(day, 1 | 2) {
                continue;
            }
            rows.push(proof);
            if matches!(day, 3 | 4) {
                continue;
            }
            rows.push(sample);
        }
    }
    let mut issues = Vec::new();
    let (rows, coverage) = reconcile(rows, Some(jobs), window(30), &mut issues).unwrap();
    assert_eq!(coverage.days["2026-12-02"], Status::Unknown);
    assert_eq!(coverage.days["2026-12-04"], Status::Missing);
    assert_eq!(coverage.days["2026-12-06"], Status::Empty);
    assert_eq!(coverage.days["2026-12-31"], Status::Today);
    assert_eq!(
        coverage
            .days
            .values()
            .filter(|&&s| s == Status::Complete)
            .count(),
        25
    );
    let data = summarize_covered(coverage, rows, Kind::Overview, at(0), at(30), issues).unwrap();
    #[derive(Deserialize)]
    struct Stats {
        requests: u64,
        hits: u64,
    }
    let first: Stats = from_str(&to_string(&data.retention[0]).unwrap()).unwrap();
    assert_eq!(first.requests, 36);
    assert_eq!(first.hits, 34);
    assert!(data.reuse.iter().any(|r| r.day == "2026-12-31"));
}

#[test]
fn one_incomplete_round_disqualifies_a_whole_day_and_a_failed_listing_proves_nothing() {
    let (a, b, first) = synthetic(0, 1, &["x86_64-linux"], &[], "built");
    let (c, _, second) = synthetic(0, 2, &["x86_64-linux"], &[], "built");
    let (rows, coverage) = reconcile(
        vec![a, b, c],
        Some(vec![first, second]),
        window(1),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(coverage.days["2026-12-01"], Status::Missing);
    let (_, unknown) = reconcile(rows, None, window(1), &mut Vec::new()).unwrap();
    assert_eq!(unknown.days["2026-12-01"], Status::Unknown);
    assert_eq!(local_day(at(0), Duration::ZERO).unwrap(), "2026-11-30");
}

#[test]
fn report_retry_keeps_original_round_and_renews_reused_platform_only() {
    let (proof, sample, _) = synthetic(0, 1, &["x86_64-linux", "aarch64-darwin"], &[], "private");
    let Record::Observation(obs) = sample.record else {
        panic!()
    };
    let mut scope = to_string(&obs.scope)
        .unwrap()
        .replace(r#""round":1"#, r#""round":2"#);
    scope = scope.replace(
        r#""aarch64-darwin":{"attempt":1"#,
        r#""aarch64-darwin":{"attempt":2"#,
    );
    let path = item(1, "private", "build", 10, true);
    let text = format!(
        r#"{{"purpose":"regular","scope":{scope},"missing":[],"platforms":[{{"system":"x86_64-linux","attempt":1,"paths":[{path}]}},{{"system":"aarch64-darwin","attempt":2,"paths":[{path}]}}]}}"#
    );
    let second = RunAttempt::try_from(2).unwrap();
    let third = RunAttempt::try_from(3).unwrap();
    let job = Candidate {
        run: proof.run,
        attempt: second,
        earliest: at(0),
        latest: at(0),
        possible: true,
    };
    let invalid = scope.replace(r#""attempt":2"#, r#""attempt":1"#);
    let mut issues = Vec::new();
    let inputs = collect(
        vec![
            (
                File::Publication,
                parse(invalid.as_bytes(), File::Publication, proof.run, second),
            ),
            (
                File::Observation,
                parse(text.as_bytes(), File::Observation, proof.run, third),
            ),
            (
                File::Observation,
                parse(text.as_bytes(), File::Observation, proof.run, second),
            ),
            (
                File::Publication,
                parse(scope.as_bytes(), File::Publication, proof.run, third),
            ),
        ],
        &mut issues,
    );
    let (rows, coverage) = reconcile(inputs, Some(vec![job]), window(1), &mut issues).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(coverage.days["2026-12-01"], Status::Complete);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].attempt, second);
    let report = summarize_covered(coverage, rows, Kind::Reuse, at(0), at(1), Vec::new()).unwrap();
    assert_eq!(
        report
            .reuse
            .iter()
            .find(|r| r.purpose == Group::All && r.platform == Group::All)
            .unwrap()
            .paths
            .counts
            .needed,
        1
    );
}

#[test]
fn delivery_retry_requires_an_accepted_receipt_from_the_build_round() {
    let run = RunId::try_from(1).unwrap();
    let delivery = RunAttempt::try_from(3).unwrap();
    let old = scope(0, 1, false).replace(r#""round":1"#, r#""round":2"#);
    let sample = format!(
        r#"{{"purpose":"regular","scope":{old},"missing":["x86_64-linux"],"platforms":[]}}"#
    );
    assert!(matches!(
        parse(old.as_bytes(), File::Publication, run, delivery),
        Err(ReportError::Scope { .. })
    ));
    assert!(matches!(
        parse(sample.as_bytes(), File::Observation, run, delivery),
        Err(ReportError::Scope { .. })
    ));
    // 平台缺少样本并不意味着没有接收它的本轮回执。
    let current = sample.replace(r#""attempt":1"#, r#""attempt":2"#);
    assert!(parse(current.as_bytes(), File::Observation, run, delivery).is_ok());
}
