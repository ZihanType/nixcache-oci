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

pub(super) fn row(day: i64, purpose: &str, paths: &str) -> Result<Row, ReportError> {
    let date = timestamp::precise_z(at(day));
    let input = "a".repeat(64);
    let baseline = "b".repeat(64);
    let raw = format!(
        r#"{{
        "measuredAt":"{date}","purpose":"{purpose}","missing":[],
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
        assert!(matches!(
            InputHash::try_from(value.clone()),
            Err(ReportError::InvalidHash { .. })
        ));
        assert!(matches!(
            BaselineHash::try_from(value),
            Err(ReportError::InvalidHash { .. })
        ));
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
    let platform = |name: &str| {
        format!(
            r#"{{"system":"{name}","attempt":1,"paths":[{a},{a}],"performance":{{"scenario":"hit"}}}}"#
        )
    };
    let linux = platform("x86_64-linux");
    let mac = platform("aarch64-darwin");
    for (records, expected) in [(linux.clone(), 14_u64), (format!("{linux},{mac}"), 28)] {
        let rows=(0..14).map(|day|{
            let date=timestamp::precise_z(at(day));
            let raw=format!(r#"{{"measuredAt":"{date}","purpose":"regular","missing":[],"platforms":[{records}]}}"#);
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
fn report_date_overflow_returns_an_error() {
    assert!(matches!(
        local_day(UtcDateTime::MAX),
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
