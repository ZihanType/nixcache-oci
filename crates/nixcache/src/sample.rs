//! 只从已核实的平台回执和同一会话的观测生成样本。任何统计故障都不改变捕获结论。
use std::collections::BTreeMap;

use nixcache_core::RunAttempt;
use serde::{Deserialize, Serialize};

use crate::stage::{Phase, Requests};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scenario {
    Hit,
    Incremental,
    Cold,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Counts {
    total: usize,
    local: Option<usize>,
    covered: usize,
    memory: Option<usize>,
    remote: Option<usize>,
    fallback: Option<usize>,
    uploaded: usize,
    copied: Option<usize>,
    cross_runner: Option<usize>,
    rerun: Option<usize>,
}

/// 独立于路径统计。某些样本没有完整的阶段计时，不能把缺测当零。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Performance {
    pub(crate) attempt: RunAttempt,
    scenario: Option<Scenario>,
    counts: Counts,
    pub(crate) status: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at_ms: Option<u64>,
    closed_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_started_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_finished_at_ms: Option<u64>,
    registration_ms: Option<u64>,
    discovery_ms: Option<u64>,
    evaluation_ms: Option<u64>,
    selection_ms: Option<u64>,
    startup_ms: Option<u64>,
    traversal_ms: Option<u64>,
    index_ms: Option<u64>,
    index_entries: Option<usize>,
    proxy_ms: Option<u64>,
    drain_ms: Option<u64>,
    reconcile_ms: Option<u64>,
    scope_ms: Option<u64>,
    closure_ms: Option<u64>,
    sent_bytes: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<Requests>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phases: Option<BTreeMap<Phase, Requests>>,
}

mod inputs;
mod output;
mod summary;
use std::{
    collections::{HashMap, HashSet},
    fs,
    num::NonZeroU64,
    path::Path,
};

use error2::prelude::*;
use nixcache_core::{
    NarDigest, OriginMetadata, PathOutcome, StoreHash, StorePath, SystemArch, json::json_error,
};
use nixcache_ghcr::ContentDigest;
pub use output::CaptureOutput;
pub(crate) use output::CaptureResult;
use serde_json::to_vec;
use zeroize::Zeroizing;

use self::inputs::{
    CopySource, Delivery, Evidence, Preparation, Reconciliation, Record, Registration, Times,
    proxy, records,
};
use crate::{
    BuilderError,
    artifact::{Purpose, ReceiptView, Run, deliver_as},
    error::builder_error,
    metrics::{during_build, metrics_error},
    receipt::Submission,
    report::{Role, Source, Timing},
    stage::{append, collect, millis, observed, read},
};

#[derive(Serialize)]
struct Item<'a> {
    id: &'a StoreHash,
    role: Role,
    bytes: NonZeroU64,
    #[serde(skip_serializing_if = "Option::is_none")]
    archive: Option<&'a NarDigest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stored: Option<NonZeroU64>,
    refs: Vec<&'a StoreHash>,
    covered: bool,
    source: Source,
    #[serde(skip)]
    uploaded: bool,
}

#[must_use]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Sample<'a> {
    system: SystemArch,
    paths: Vec<Item<'a>>,
    timing: Timing,
    receipt: ContentDigest,
    #[serde(skip_serializing_if = "Option::is_none")]
    official_lookups: Option<Vec<&'a StoreHash>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sibling_candidates: Option<Vec<&'a StoreHash>>,
    performance: Performance,
}

struct EvidenceSet {
    initial: Option<Preparation>,
    records: HashMap<StorePath, Record>,
    deliveries: HashMap<StoreHash, Delivery>,
    evidence: Evidence,
}

impl EvidenceSet {
    fn source(
        &self,
        path: &StorePath,
        role: Role,
        signed: bool,
        origin: &OriginMetadata,
        publisher: Option<&OriginMetadata>,
    ) -> Source {
        if role == Role::Probe {
            return Source::Probe;
        }
        let Some(initial) = &self.initial else {
            return Source::Missing;
        };
        if initial.before.contains(path) {
            return Source::Local;
        }
        if self.records.contains_key(path) {
            return Source::Built;
        }
        match self.evidence.copies.get(path) {
            Some(CopySource::External) if signed => Source::Other,
            Some(CopySource::Proxy) => match self.deliveries.get(path.hash()) {
                // 归档与证据对应关系已逐路径核对。没有私有归档的路径有官方签名。
                None => Source::Other,
                Some(delivery) if delivery.served && delivery.verified => {
                    private_source(origin, publisher)
                }
                Some(_) => Source::Unknown,
            },
            Some(CopySource::External | CopySource::Unknown) | None => Source::Unknown,
        }
    }

    fn paths<'a>(
        &'a self,
        submission: &'a Submission,
        timing: &mut Timing,
    ) -> Result<Vec<Item<'a>>, BuilderError> {
        let capture = &submission.capture;
        let receipt = &submission.receipt;
        let origin = &receipt.origin;
        let runtime: HashSet<_> = capture.runtime.iter().collect();
        let mut paths = Vec::with_capacity(capture.paths.len());
        for item in &capture.paths {
            let path = &item.path;
            let id = path.hash();
            let role = if capture.probe.as_ref() == Some(path) {
                Role::Probe
            } else if runtime.contains(path) {
                Role::Runtime
            } else {
                Role::Build
            };
            let candidate = capture.private.get(id);
            let delivery = self.deliveries.get(id);
            match (candidate, delivery) {
                (None, None) => {}
                (Some(c), Some(d))
                    if c.entry.nar_digest == d.archive
                        && c.entry.narinfo_meta.file_size == Some(d.stored) => {}
                _ => {
                    return metrics_error::Archive2 { hash: id.clone() }
                        .fail()
                        .context(builder_error::Metrics2);
                }
            }
            let publisher = candidate.and_then(|c| c.entry.origin.as_ref());
            let uploaded = matches!(receipt.outcomes.get(id), Some(PathOutcome::Uploaded(_)));
            // 本机新清单即使复用已有正文也有通知延迟。已复用的旧条目不参与。
            if role != Role::Probe
                && candidate.is_some_and(|c| c.staged)
                && publisher == Some(origin)
            {
                if let Some(delay) = self.records.get(path).and_then(Record::latency) {
                    timing.latency_ms.push(delay);
                } else {
                    timing.unknown = timing
                        .unknown
                        .checked_add(1)
                        .context(metrics_error::Overflow2)
                        .context(builder_error::Metrics2)?;
                }
            }
            paths.push(Item {
                id,
                role,
                bytes: item.nar_size,
                archive: delivery.map(|d| &d.archive),
                stored: delivery.map(|d| d.stored),
                refs: item.references.iter().map(StorePath::hash).collect(),
                covered: delivery.is_some_and(|d| d.covered),
                source: self.source(path, role, !item.signatures.is_empty(), origin, publisher),
                uploaded,
            });
        }
        Ok(paths)
    }
}

fn private_source(reader: &OriginMetadata, publisher: Option<&OriginMetadata>) -> Source {
    let Some(writer) = publisher.filter(|writer| writer.run_id == reader.run_id) else {
        return Source::Private;
    };
    if writer.run_attempt < reader.run_attempt {
        Source::Rerun
    } else if writer.run_attempt == reader.run_attempt && writer.runner_id != reader.runner_id {
        Source::CrossRunner
    } else {
        Source::Private
    }
}

impl Counts {
    fn measure(
        paths: &[Item<'_>],
        reconciliation: Option<&Reconciliation>,
        partial: bool,
    ) -> (Self, Option<Scenario>) {
        let items = paths.iter().filter(|p| p.role != Role::Probe);
        let measured = !items.clone().any(|p| p.source == Source::Missing);
        let count = |source| measured.then(|| items.clone().filter(|p| p.source == source).count());
        let matched =
            |ids: &HashSet<StoreHash>| items.clone().filter(|p| ids.contains(p.id)).count();
        let total = items.clone().count();
        let covered = items.clone().filter(|p| p.covered).count();
        let uploaded = items.clone().filter(|p| p.uploaded).count();
        let private = items.clone().filter(|p| p.archive.is_some()).count();
        // 完全命中只作候选。增量要求构建前覆盖严格超过私有路径半数。
        let scenario = if partial || total == 0 {
            None
        } else if uploaded == 0 {
            Some(Scenario::Hit)
        } else if covered > private.div_euclid(2) {
            Some(Scenario::Incremental)
        } else {
            Some(Scenario::Cold)
        };
        (
            Self {
                total,
                covered,
                uploaded,
                local: count(Source::Local),
                cross_runner: count(Source::CrossRunner),
                rerun: count(Source::Rerun),
                copied: measured.then(|| {
                    items
                        .clone()
                        .filter(|p| {
                            matches!(
                                p.source,
                                Source::Private
                                    | Source::Rerun
                                    | Source::CrossRunner
                                    | Source::Other
                            )
                        })
                        .count()
                }),
                memory: reconciliation.map(|r| matched(&r.memory)),
                remote: reconciliation.map(|r| matched(&r.remote)),
                fallback: reconciliation.map(|r| matched(&r.fallback)),
            },
            scenario,
        )
    }
}

/// `None` 表示计时缺失或时钟回拨，单项缺测无需丢弃路径样本。
fn duration(start: Option<u64>, end: Option<u64>) -> Option<u64> {
    end?.checked_sub(start?)
}

fn receipt_time(session: &Path) -> Result<u64, BuilderError> {
    let modified = fs::metadata(session.join("receipt.json"))
        .and_then(|m| m.modified())
        .context(builder_error::Io2)?;
    millis(modified).attach()
}

fn deliver(
    run: &Run<'_>,
    dir: &Path,
    session: &Path,
    view: &ReceiptView<'_>,
    summary: &Path,
) -> Result<(), BuilderError> {
    let submission = view.submission();
    let attempt = submission.receipt.origin.run_attempt;
    let initial: Option<Preparation> = observed(
        "构建前基线",
        read(&session.join("preparation.json")).attach(),
    );
    let reconciliation: Option<Reconciliation> = observed(
        "收尾补漏计量",
        read(&session.join("reconciliation.json")).attach(),
    );
    let drain: Option<Times> = observed("排空计时", read(&session.join("drained.json")).attach());
    let closed = observed("回执完成时间", receipt_time(session).attach());
    let registration: Option<Registration> = observed(
        "目标登记计时",
        read(&dir.join("registration.json")).attach(),
    );
    let proxy = observed(
        "代理计时",
        proxy(&dir.join("proxy-timing.json"), attempt).attach(),
    );
    let data = EvidenceSet {
        initial,
        evidence: read(&dir.join("reuse-evidence.json")).attach()?,
        records: records(&session.join("stream.jsonl")).attach()?,
        deliveries: read(&session.join("reused.json")).attach()?,
    };
    let start = data.evidence.started_at_ms;
    let end = data.evidence.finished_at_ms;
    let build_ms = duration(start, end);
    let transfer = observed(
        "上传计量",
        during_build(&dir.join("nixcache-uploads/stream.jsonl"), start, end).attach(),
    );
    let operations = observed(
        "GHCR 请求计量",
        collect(&dir.join("operations.private"), |at| match start.zip(end) {
            Some((a, b)) if a <= b && at < a => Phase::Startup,
            Some((a, b)) if a <= b && at < b => Phase::Build,
            Some((a, b)) if a <= b => Phase::Finish,
            _ => Phase::Unknown,
        })
        .attach(),
    );
    let mut timing = Timing {
        build_ms,
        finish_ms: duration(end, closed),
        upload_bytes: transfer.as_ref().and_then(|t| t.bytes),
        overlap_ms: transfer.as_ref().and_then(|t| t.overlap),
        latency_ms: Vec::new(),
        unknown: 0,
    };
    let paths = data.paths(submission, &mut timing).attach()?;
    let rec = reconciliation.as_ref();
    let (counts, scenario) = Counts::measure(&paths, rec, submission.capture.partial.is_some());
    let registration = registration.as_ref();
    let began = [
        registration.and_then(|r| r.times.started_at_ms),
        proxy.as_ref().and_then(|p| p.started_at_ms),
    ]
    .into_iter()
    .flatten()
    .min();
    let performance = Performance {
        attempt,
        scenario,
        counts,
        status: data.evidence.status,
        started_at_ms: began,
        closed_at_ms: closed,
        build_started_at_ms: start,
        build_finished_at_ms: end,
        registration_ms: registration.and_then(|r| r.times.duration()),
        discovery_ms: registration.and_then(|r| duration(r.discovery_at_ms, r.discovered_at_ms)),
        evaluation_ms: registration.and_then(|r| duration(r.discovered_at_ms, r.evaluated_at_ms)),
        selection_ms: registration.and_then(|r| duration(r.evaluated_at_ms, r.selected_at_ms)),
        startup_ms: duration(began, start),
        traversal_ms: data.initial.as_ref().map(|p| p.traversal_ms),
        index_ms: data.initial.as_ref().map(|p| p.index_ms),
        index_entries: data.initial.as_ref().map(|p| p.index_entries),
        proxy_ms: proxy.as_ref().and_then(Times::duration),
        drain_ms: drain.as_ref().and_then(Times::duration),
        reconcile_ms: rec.map(|r| r.reconcile_ms),
        scope_ms: rec.map(|r| r.scope_ms),
        closure_ms: rec.map(|r| r.closure_ms),
        sent_bytes: transfer.map(|t| t.total),
        total: operations.as_ref().map(|r| r.total.clone()),
        phases: operations.map(|r| r.phases),
    };
    let sample = Sample {
        system: submission.receipt.system,
        receipt: ContentDigest::from_bytes(view.bytes()),
        timing,
        performance,
        official_lookups: rec.map(|r| {
            paths
                .iter()
                .filter(|p| r.official_lookups.contains(p.id) && p.archive.is_none())
                .map(|p| p.id)
                .collect()
        }),
        sibling_candidates: rec.and_then(|r| r.sibling_candidates.as_ref()).map(|ids| {
            paths
                .iter()
                .filter(|p| {
                    ids.contains(p.id)
                        && submission
                            .capture
                            .private
                            .get(p.id)
                            .is_some_and(|c| c.staged)
                })
                .map(|p| p.id)
                .collect()
        }),
        paths,
    };
    let bytes = Zeroizing::new(
        to_vec(&sample)
            .context(json_error::Encode2)
            .context(builder_error::Json2)?,
    );
    deliver_as(
        run,
        Purpose::Sample,
        &dir.join(format!("sample-{}.enc", sample.system)),
        &bytes,
    )
    .context(builder_error::Artifact2)?;
    append(summary, &sample.summary()).attach()
}

#[cfg(test)]
mod tests {
    use nixcache_core::json::from_str;

    use super::*;

    const PATH: &str = "/nix/store/00000000000000000000000000000000-private";

    #[test]
    fn copy_requires_baseline_verified_proxy_and_no_local_build() {
        let path = StorePath::parse(PATH).unwrap();
        let reader: OriginMetadata =
            from_str(r#"{"run_id":42,"run_attempt":2,"runner_id":"reader","job_id":"build"}"#)
                .unwrap();
        let mut writer = reader.clone();
        writer.runner_id = "writer".parse().unwrap();
        let mut set = EvidenceSet {
            initial: None,
            records: HashMap::new(),
            deliveries: HashMap::new(),
            evidence: from_str(r#"{"startedAtMs":2,"finishedAtMs":8,"status":0}"#).unwrap(),
        };
        let identify = |data: &EvidenceSet, publisher: &OriginMetadata| {
            data.source(&path, Role::Build, false, &reader, Some(publisher))
        };
        assert_eq!(
            set.source(&path, Role::Probe, false, &reader, None),
            Source::Probe
        );
        assert_eq!(identify(&set, &reader), Source::Missing);
        set.initial = Some(
            from_str(r#"{"before":[],"traversalMs":2,"indexMs":3,"indexEntries":8}"#).unwrap(),
        );
        set.evidence
            .copies
            .insert(path.clone(), CopySource::External);
        assert_eq!(identify(&set, &writer), Source::Unknown);
        assert_eq!(
            set.source(&path, Role::Build, true, &reader, None),
            Source::Other
        );
        set.evidence.copies.insert(path.clone(), CopySource::Proxy);
        set.deliveries.insert(
            path.hash().clone(),
            Delivery {
                archive: NarDigest::new_sha256(&"a".repeat(64)).unwrap(),
                stored: NonZeroU64::MIN,
                covered: true,
                verified: false,
                served: true,
            },
        );
        assert_eq!(identify(&set, &writer), Source::Unknown);
        set.deliveries.get_mut(path.hash()).unwrap().verified = true;
        assert_eq!(identify(&set, &reader), Source::Private);
        assert_eq!(identify(&set, &writer), Source::CrossRunner);
        writer.run_attempt = "1".parse().unwrap();
        assert_eq!(identify(&set, &writer), Source::Rerun);
        writer.run_id = "41".parse().unwrap();
        assert_eq!(identify(&set, &writer), Source::Private);
        let record = |outcome: &str| {
            from_str::<Record>(&format!(r#"{{"path":"{PATH}","built":true,"outcome":"{outcome}","observedAtMs":2,"finishedAtMs":9}}"#)).unwrap()
        };
        assert_eq!(record("deferred").latency(), None);
        let prepared = record("prepared");
        assert_eq!(prepared.latency(), Some(7));
        set.records.insert(path.clone(), prepared);
        assert_eq!(identify(&set, &writer), Source::Built);
        set.initial.as_mut().unwrap().before.insert(path.clone());
        assert_eq!(identify(&set, &writer), Source::Local);
    }

    #[test]
    fn scenarios_exclude_probes_and_do_not_impute_missing_observations() {
        let path = StorePath::parse(PATH).unwrap();
        let digest = NarDigest::new_sha256(&"b".repeat(64)).unwrap();
        let item = |source: Source, role: Role, covered: bool, uploaded: bool| Item {
            id: path.hash(),
            role,
            source,
            covered,
            uploaded,
            refs: Vec::new(),
            bytes: NonZeroU64::MIN,
            archive: Some(&digest),
            stored: Some(NonZeroU64::MIN),
        };
        let mut items = vec![
            item(Source::Probe, Role::Probe, false, true),
            item(Source::Rerun, Role::Build, true, false),
        ];
        let (counts, scenario) = Counts::measure(&items, None, false);
        assert_eq!(scenario, Some(Scenario::Hit));
        assert_eq!(
            (counts.total, counts.uploaded, counts.copied, counts.rerun),
            (1, 0, Some(1), Some(1))
        );
        items.push(item(Source::Built, Role::Runtime, false, true));
        assert_eq!(Counts::measure(&items, None, false).1, Some(Scenario::Cold));
        items.push(item(Source::Missing, Role::Build, true, false));
        let (counts, scenario) = Counts::measure(&items, None, false);
        assert_eq!(scenario, Some(Scenario::Incremental));
        assert_eq!(
            (counts.memory, counts.local, counts.copied),
            (None, None, None)
        );
        assert_eq!(Counts::measure(&items, None, true).1, None);
        assert_eq!(duration(Some(10), Some(2)), None);
    }
}
