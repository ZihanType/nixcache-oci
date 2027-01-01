//! 只下载统计附件。上传报告跨尝试累计，盘点和观测独立记录每轮结果。
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs,
    num::NonZeroU64,
};

use error2::prelude::*;
use futures_util::{StreamExt, stream};
use nixcache_core::{NarDigest, RunAttempt, RunId, StoreHash, json::from_slice, timestamp};
use serde::{Deserialize, Deserializer, de::IgnoredAny};
use tempfile::tempdir;
use time::UtcDateTime;
use tokio::process::Command;

use super::{
    BaselineHash, InputHash, Issue, Item, Kind, Observation, Platform, Purpose as SamplePurpose,
    Record, ReportArgs, ReportError, Role, Row, Source, System, Timing,
};
use crate::{
    BuilderError,
    artifact::{Purpose, ReportKey},
    error::builder_error,
    options::args::auth::github,
    report::{issue, report_error},
};

// Action 对缺少的归档和对照组标识省略字段。显式 null 不是合法的摘要或大小。
pub(super) fn present<'de, D, T>(decoder: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(decoder).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathRecord {
    id: StoreHash,
    role: Role,
    bytes: NonZeroU64,
    source: Source,
    covered: bool,
    #[serde(default, deserialize_with = "present")]
    archive: Option<NarDigest>,
    #[serde(default, deserialize_with = "present")]
    stored: Option<NonZeroU64>,
    refs: Vec<StoreHash>,
}

impl TryFrom<PathRecord> for Item {
    type Error = ReportError;

    fn try_from(path: PathRecord) -> Result<Self, Self::Error> {
        if (path.role == Role::Probe) != (path.source == Source::Probe) {
            return report_error::ProbeSource2.fail();
        }
        let archive = match (path.archive, path.stored) {
            (Some(digest), Some(size)) => Some((digest, size)),
            (None, None) => None,
            _ => return report_error::ArchiveFields2.fail(),
        };
        Ok(Self {
            id: path.id,
            role: path.role,
            source: path.source,
            bytes: path.bytes,
            covered: path.covered,
            refs: path.refs,
            archive,
        })
    }
}

#[derive(Deserialize)]
struct Run {
    id: RunId,
}
#[derive(Deserialize)]
struct Attachment {
    name: String,
    created_at: String,
    expired: bool,
    workflow_run: Option<Run>,
}
#[derive(Deserialize)]
struct Page {
    artifacts: Vec<Attachment>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum File {
    Observation,
    Upload,
    Inventory,
}

impl File {
    fn name(self) -> &'static str {
        match self {
            Self::Observation => "observation.enc",
            Self::Upload => "upload-report.json",
            Self::Inventory => "ghcr-storage-report.enc",
        }
    }

    /// `None` 表示上传量报告是明文，读取时无需指定解密用途。
    fn purpose(self) -> Option<Purpose> {
        match self {
            Self::Observation => Some(Purpose::Observation),
            Self::Upload => None,
            Self::Inventory => Some(Purpose::Inventory),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Observation => "观测记录",
            Self::Upload => "上传量",
            Self::Inventory => "存储盘点",
        }
    }
}

/// `None` 表示文件名不属于请求的报告类型与尝试编号，无需读取其内容。
fn classify(name: &str, kind: Kind) -> Option<(File, RunAttempt)> {
    let (prefix, number) = name.rsplit_once("-attempt-")?;
    let file = match (prefix, kind) {
        ("nixcache-observation", Kind::Reuse | Kind::Retention | Kind::Overview) => {
            File::Observation
        }
        ("nixcache-upload-report", Kind::Uploads | Kind::Overview) => File::Upload,
        ("ghcr-storage-report", Kind::Uploads | Kind::Overview) => File::Inventory,
        _ => return None,
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "这里只匹配按尝试编号命名的附件，不符合命名规则的文件不参与报告"
    )]
    let attempt = number.parse::<RunAttempt>().ok()?;
    (number == attempt.to_string()).then_some((file, attempt))
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
struct Measured(UtcDateTime);

impl TryFrom<String> for Measured {
    type Error = ReportError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        timestamp::parse(&raw)
            .map(Self)
            .context(report_error::InvalidTime2)
    }
}

// 上传量与盘点仅投影采集时间、总字节和完整性。其余作业明细由各自报告负责。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadReport {
    measured_at: Measured,
    uploads: Uploads,
}
#[derive(Deserialize)]
struct Uploads {
    bytes: u128,
    complete: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InventoryReport {
    measured_at: Measured,
    inventory: Inventory,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Inventory {
    total_bytes: u128,
    complete: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SampleReport {
    measured_at: Measured,
    purpose: SamplePurpose,
    platforms: Vec<PlatformRecord>,
    missing: Vec<System>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlatformRecord {
    system: System,
    paths: Vec<PathRecord>,
    attempt: RunAttempt,
    #[serde(default, deserialize_with = "present")]
    input: Option<InputHash>,
    #[serde(default, deserialize_with = "present")]
    baseline: Option<BaselineHash>,
    timing: Option<Timing>,
    // performance 属于 Action 生成的独立性能报告，历史统计只消费上面的计时与路径。
    #[serde(rename = "performance")]
    _performance: Option<IgnoredAny>,
}

/// 去重仅限单个平台的本次观测。两个统计不能分别挑选冲突记录。
#[must_use]
pub(super) struct Paths(Vec<Item>);

impl Paths {
    pub(super) fn iter(&self) -> std::slice::Iter<'_, Item> {
        self.0.iter()
    }
}

impl TryFrom<Vec<PathRecord>> for Paths {
    type Error = ReportError;

    fn try_from(records: Vec<PathRecord>) -> Result<Self, Self::Error> {
        let mut paths = BTreeMap::new();
        for record in records {
            let item = Item::try_from(record).attach()?;
            match paths.entry(item.id.clone()) {
                Entry::Vacant(slot) => {
                    slot.insert(item);
                }
                Entry::Occupied(slot) if slot.get() != &item => {
                    return report_error::ConflictingPath2 { hash: item.id }.fail();
                }
                Entry::Occupied(_) => {}
            }
        }
        Ok(Self(paths.into_values().collect()))
    }
}

impl SampleReport {
    fn into_row(self, run: RunId, attempt: RunAttempt) -> Result<Row, ReportError> {
        let mut systems = BTreeSet::new();
        for &system in &self.missing {
            if !systems.insert(system) {
                return report_error::DuplicateSystem2.fail();
            }
        }
        let mut platforms = Vec::new();
        for record in self.platforms {
            if record.attempt > attempt {
                return report_error::FutureAttempt2 {
                    expected: record.attempt,
                    actual: attempt,
                }
                .fail();
            }
            if !systems.insert(record.system) {
                return report_error::DuplicateSystem2.fail();
            }
            platforms.push(Platform {
                system: record.system,
                paths: record.paths.try_into().attach()?,
                attempt: record.attempt,
                input: record.input,
                baseline: record.baseline,
                timing: record.timing,
            });
        }
        if systems.is_empty() {
            return report_error::NoPlatforms2.fail();
        }
        Ok(Row {
            at: self.measured_at.0,
            run,
            attempt,
            record: Record::Observation(Observation {
                purpose: self.purpose,
                platforms,
                missing: self.missing,
            }),
        })
    }
}

pub(super) fn parse(
    bytes: &[u8],
    file: File,
    run: RunId,
    attempt: RunAttempt,
) -> Result<Row, ReportError> {
    let (Measured(at), record) = match file {
        File::Upload => {
            let UploadReport {
                measured_at,
                uploads: Uploads { bytes, complete },
            } = from_slice(bytes).context(report_error::Json2)?;
            (measured_at, Record::Uploads { bytes, complete })
        }
        File::Inventory => {
            let InventoryReport {
                measured_at,
                inventory:
                    Inventory {
                        total_bytes,
                        complete,
                    },
            } = from_slice(bytes).context(report_error::Json2)?;
            (
                measured_at,
                Record::Inventory {
                    bytes: total_bytes,
                    complete,
                },
            )
        }
        File::Observation => {
            return from_slice::<SampleReport>(bytes)
                .context(report_error::Json2)?
                .into_row(run, attempt)
                .attach();
        }
    };
    Ok(Row {
        at,
        run,
        attempt,
        record,
    })
}

pub(super) async fn actions(
    args: &ReportArgs,
    since: UtcDateTime,
    issues: &mut Vec<Issue>,
) -> Result<Vec<Row>, BuilderError> {
    let token = args.auth.resolve_token().context(builder_error::Cli2)?;
    let token = token.as_str();
    let repo = &args.repo;
    let mut selected = BTreeMap::new();
    for page in 1_usize.. {
        let output = Command::from(github(token))
            .args([
                "api",
                &format!("repos/{repo}/actions/artifacts?per_page=100&page={page}"),
            ])
            .output()
            .await
            .context(builder_error::Io2)?;
        if !output.status.success() {
            issues.push(
                report_error::Github2 {
                    value: output.status,
                }
                .build()
                .context(issue::Listing2 { page }),
            );
            break;
        }
        let items = match from_slice::<Page>(&output.stdout).attach() {
            Ok(page) => page.artifacts,
            Err(e) => {
                issues.push(
                    e.context(report_error::Json2)
                        .context(issue::Listing2 { page }),
                );
                break;
            }
        };
        let mut done = items.len() < 100;
        for item in items {
            if timestamp::parse(&item.created_at).is_some_and(|at| at < since) {
                done = true;
                continue;
            }
            let Some((file, attempt)) = classify(&item.name, args.kind) else {
                continue;
            };
            let Some(run) = item.workflow_run else {
                issues.push(
                    issue::MissingRun2 {
                        value: file.label(),
                    }
                    .build(),
                );
                continue;
            };
            if item.expired {
                continue;
            }
            let round = (file != File::Upload).then_some(attempt);
            let slot = selected
                .entry((run.id, file, round))
                .or_insert_with(|| (attempt, item.name.clone()));
            if attempt > slot.0 {
                *slot = (attempt, item.name);
            }
        }
        if done {
            break;
        }
    }
    let key = if selected.keys().any(|(_, file, _)| file.purpose().is_some()) {
        Some(
            ReportKey::local(args.artifact_key_file.as_deref())
                .context(report_error::Artifact2)
                .context(builder_error::Report2)?,
        )
    } else {
        None
    };
    let key = key.as_ref();
    let jobs = stream::iter(selected)
        .map(|((run, file, _), (attempt, name))| async move {
            let result: Result<Row, ReportError> = async {
                let dir = tempdir().context(report_error::Io2)?;
                let output = Command::from(github(token))
                    .args([
                        "run",
                        "download",
                        &run.to_string(),
                        "--name",
                        &name,
                        "--repo",
                        repo,
                        "--dir",
                    ])
                    .arg(dir.path())
                    .output()
                    .await
                    .context(report_error::Io2)?;
                if !output.status.success() {
                    return report_error::Github2 {
                        value: output.status,
                    }
                    .fail();
                }
                let path = dir.path().join(file.name());
                if path.is_symlink() {
                    return report_error::Symlink2.fail();
                }
                let bytes = fs::read(path).context(report_error::Io2)?;
                if let Some(purpose) = file.purpose() {
                    let raw = key
                        .expect("已加载报告密钥")
                        .read(bytes, purpose, repo, run, attempt)
                        .context(report_error::Artifact2)?;
                    parse(&raw, file, run, attempt).attach()
                } else {
                    parse(&bytes, file, run, attempt).attach()
                }
            }
            .await
            .attach();
            (file, result)
        })
        .buffered(4)
        .collect::<Vec<_>>()
        .await;
    Ok(collect(jobs, issues))
}

// 每份附件独立验证。错误只向导出报告交付序号，保留其他可用观测。
pub(super) fn collect(
    jobs: Vec<(File, Result<Row, ReportError>)>,
    issues: &mut Vec<Issue>,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for (index, (file, result)) in jobs.into_iter().enumerate() {
        match result {
            Ok(row) => rows.push(row),
            Err(source) => issues.push(source.context(issue::Attachment2 {
                index: index.saturating_add(1),
                label: file.label(),
            })),
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_measurement_and_incomplete_archive_keep_their_error_categories() {
        assert!(matches!(
            Measured::try_from("bad date".to_owned()),
            Err(ReportError::InvalidTime { .. })
        ));
        let bytes=br#"{"id":"00000000000000000000000000000000","role":"build","bytes":10,"source":"unknown","covered":false,"stored":1,"refs":[]}"#;
        let record = from_slice::<PathRecord>(bytes).unwrap();
        assert!(matches!(
            Item::try_from(record),
            Err(ReportError::ArchiveFields { .. })
        ));
    }

    #[test]
    fn selects_only_summary_files() {
        for name in [
            "nixcache-observation",
            "nixcache-observation-attempt-0",
            "nixcache-observation-attempt-invalid",
            "nixcache-observation-attempt-+1",
            "nixcache-receipt-x86_64-linux",
            "nixcache-publication",
            "nixcache-plan",
            "nixcache-upload-report-attempt-x",
        ] {
            assert!(classify(name, Kind::Overview).is_none());
        }
        assert_eq!(
            classify("nixcache-observation-attempt-3", Kind::Retention),
            Some((File::Observation, RunAttempt::try_from(3).unwrap()))
        );
        assert_eq!(
            classify("nixcache-upload-report-attempt-4", Kind::Uploads)
                .unwrap()
                .1
                .get(),
            4
        );
    }
}
