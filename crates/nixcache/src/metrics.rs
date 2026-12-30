//! 上传以每次 HTTP 请求实际发送的正文计量，失败尝试和重试分别统计。
use error2::prelude::*;
use nixcache_core::Repository;
use nixcache_core::{
    RunAttempt, SystemArch,
    json::{JsonError, from_slice},
    timestamp,
};
use nixcache_ghcr::{ContentDigest, UploadRequestId as RequestId};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::to_vec_pretty;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    fmt, fs, io,
    path::{Path, PathBuf},
    str::FromStr,
};
use thiserror::Error;
use time::UtcDateTime;
use zeroize::Zeroizing;

use crate::{
    BuilderError,
    artifact::{ArtifactError, Run, open_metrics},
    error::Failures,
    inputs::Inputs,
};

// 单个计量产物最大 16 MiB，损坏的日志不能无限分配内存。
const JOURNAL_LIMIT: u64 = 16 << 20;

#[derive(Debug, Error)]
pub enum MetricsError {
    #[error("无法打开计量附件密钥")]
    Key(#[source] ArtifactError),
    #[error("上传计量不完整，已保存部分报告{0}")]
    Incomplete(Failures<Failure>),
}

#[derive(Debug, Error)]
enum Problem {
    #[error("上传计量合计溢出")]
    Overflow,
    #[error("独立正文大小超过私有上传量")]
    Inconsistent,
    #[error("无法核对预期计量来源")]
    Expected(#[source] JsonError),
    #[error("无法读取计量文件或目录")]
    Read(#[from] io::Error),
    #[error("计量来源无效")]
    Unknown,
    #[error("计量文件类型无效或超过上限")]
    File,
    #[error("计量附件重复")]
    Duplicate,
    #[error("缺少计量文件")]
    Missing,
    #[error("计量附件认证失败")]
    Authentication(#[source] ArtifactError),
    #[error("第 {line} 行计量记录无效")]
    Record {
        line: usize,
        #[source]
        source: JsonError,
    },
    #[error("第 {0} 行计量版本无效")]
    Version(usize),
    #[error("第 {0} 行时间顺序无效")]
    TimeOrder(usize),
    #[error("第 {0} 行分块与实际字节数不符")]
    TimelineSize(usize),
    #[error("第 {0} 行缺少请求体身份")]
    Identity(usize),
    #[error("第 {0} 行请求编号重复或顺序无效")]
    Order(usize),
    #[error("第 {0} 行开始的请求中断")]
    Interrupted(usize),
    #[error("缺少计量初始化记录")]
    Uninitialized,
    #[error("没有可核对的计量来源")]
    Empty,
}

#[derive(Debug, Error)]
#[error("{label} {problem}")]
pub struct Failure {
    label: String,
    #[source]
    problem: Problem,
    // 文件名只在本地排查，公开摘要只显示固定标签和问题分类。
    pub path: PathBuf,
}

impl Serialize for Failure {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Stage {
    Prepare,
    Publish,
    Gc,
    Build(SystemArch),
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Source {
    stage: Stage,
    attempt: RunAttempt,
}

impl FromStr for Source {
    type Err = Problem;
    fn from_str(raw: &str) -> Result<Self, Problem> {
        let (prefix, n) = raw.rsplit_once("-attempt-").ok_or(Problem::Unknown)?;
        let attempt = n.parse::<RunAttempt>().map_err(|_| Problem::Unknown)?;
        if n != attempt.to_string() {
            return Err(Problem::Unknown);
        }
        let stage = match prefix {
            "nixcache-upload-prepare" => Stage::Prepare,
            "nixcache-upload-publish" => Stage::Publish,
            "nixcache-upload-gc" => Stage::Gc,
            _ => {
                let system = prefix
                    .strip_prefix("nixcache-upload-build-")
                    .ok_or(Problem::Unknown)?;
                Stage::Build(system.parse().map_err(|_| Problem::Unknown)?)
            }
        };
        Ok(Self { stage, attempt })
    }
}

impl Source {
    fn label(self) -> String {
        let job = match self.stage {
            Stage::Prepare => "缓存初始化".into(),
            Stage::Publish => "索引与账本".into(),
            Stage::Gc => "GC 元数据上传".into(),
            Stage::Build(system) => format!("{system} 上传"),
        };
        format!("{job}（第 {} 次运行）", self.attempt)
    }

    fn private(self) -> bool {
        matches!(self.stage, Stage::Build(_) | Stage::Publish)
    }

    fn from_label(raw: &str) -> Result<Self, Problem> {
        let (job, n) = raw
            .strip_suffix(" 次运行）")
            .and_then(|s| s.rsplit_once("（第 "))
            .ok_or(Problem::Unknown)?;
        let stage = match job {
            "缓存初始化" => Stage::Prepare,
            "索引与账本" => Stage::Publish,
            "GC 元数据上传" => Stage::Gc,
            _ => Stage::Build(
                job.strip_suffix(" 上传")
                    .ok_or(Problem::Unknown)?
                    .parse()
                    .map_err(|_| Problem::Unknown)?,
            ),
        };
        let source = Self {
            stage,
            attempt: n.parse().map_err(|_| Problem::Unknown)?,
        };
        if source.label() != raw {
            return Err(Problem::Unknown);
        }
        Ok(source)
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stage = match self.stage {
            Stage::Prepare => "prepare".into(),
            Stage::Publish => "publish".into(),
            Stage::Gc => "gc".into(),
            Stage::Build(system) => format!("build-{system}"),
        };
        write!(f, "nixcache-upload-{stage}-attempt-{}", self.attempt)
    }
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "lowercase", deny_unknown_fields)]
enum Event {
    Journal {
        version: u32,
    },
    Begin {
        id: RequestId,
        object: Option<ContentDigest>,
    },
    End {
        id: RequestId,
        body_bytes: u64,
        timeline: Vec<(u64, u64)>,
    },
}

enum Request {
    Started {
        line: usize,
        object: Option<ContentDigest>,
    },
    Finished,
}

fn journal(
    data: &[u8],
    mut objects: Option<&mut HashMap<ContentDigest, u64>>,
) -> (u128, Vec<Problem>) {
    let mut issues = Vec::new();
    let mut requests = HashMap::new();
    let mut initialized = false;
    let mut total = 0u128;
    for (index, raw) in data.split(|&b| b == b'\n').enumerate() {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line = index.saturating_add(1);
        let event = match from_slice::<Event>(raw).attach() {
            Ok(event) => event,
            Err(source) => {
                issues.push(Problem::Record { line, source });
                continue;
            }
        };
        match event {
            Event::Journal { version: 1 } => initialized = true,
            Event::Journal { .. } => {
                initialized = false;
                issues.push(Problem::Version(line));
            }
            _ if !initialized => issues.push(Problem::Order(line)),
            Event::Begin { id, object } => {
                if objects.is_some() && object.is_none() {
                    issues.push(Problem::Identity(line));
                }
                if let Entry::Vacant(slot) = requests.entry(id) {
                    slot.insert(Request::Started { line, object });
                } else {
                    issues.push(Problem::Order(line));
                }
            }
            Event::End {
                id,
                body_bytes,
                timeline,
            } => {
                // 与 capture/sample.mjs 使用相同的分块约束。损坏请求不能贡献上传字节。
                if !timeline.is_sorted_by_key(|&(at, _)| at) {
                    issues.push(Problem::TimeOrder(line));
                    continue;
                }
                if timeline
                    .iter()
                    .map(|&(_, n)| n)
                    .try_fold(0u64, u64::checked_add)
                    != Some(body_bytes)
                {
                    issues.push(Problem::TimelineSize(line));
                    continue;
                }
                let Some(request @ Request::Started { .. }) = requests.get_mut(&id) else {
                    issues.push(Problem::Order(line));
                    continue;
                };
                // 失败请求和重试都从正文起点发送，同一身份只保留最长前缀。
                if let Request::Started {
                    object: Some(object),
                    ..
                } = request
                    && let Some(objects) = objects.as_mut()
                {
                    let longest = objects.entry(object.clone()).or_default();
                    *longest = (*longest).max(body_bytes);
                }
                *request = Request::Finished;
                if let Some(next) = total.checked_add(u128::from(body_bytes)) {
                    total = next;
                } else {
                    issues.push(Problem::Overflow);
                }
            }
        }
    }
    if !initialized {
        issues.push(Problem::Uninitialized)
    }
    for request in requests.into_values() {
        if let Request::Started { line, .. } = request {
            issues.push(Problem::Interrupted(line));
        }
    }
    (total, issues)
}

#[derive(Serialize)]
struct MeasuredSource {
    key: String,
    label: String,
    bytes: u128,
    complete: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Uploads<'a> {
    bytes: u128,
    index_bytes: Option<u128>,
    duplicate_bytes: Option<u128>,
    distinct_bodies: Option<usize>,
    sources: Vec<MeasuredSource>,
    unassigned: Vec<String>,
    issues: &'a [Failure],
    complete: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report<'a> {
    measured_at: String,
    uploads: Uploads<'a>,
}

fn expected_sources(
    path: &Path,
    names: &mut BTreeSet<Source>,
    unassigned: &mut Vec<String>,
    issues: &mut Vec<Failure>,
) {
    let mut fail = |path: &Path, problem| {
        issues.push(Failure {
            label: "计量来源".into(),
            path: path.into(),
            problem,
        })
    };
    match fs::read(path) {
        Err(e) => fail(path, e.into()),
        Ok(bytes) => match from_slice::<BTreeMap<String, String>>(&bytes).attach() {
            Err(e) => fail(path, Problem::Expected(e)),
            Ok(entries) => {
                for (key, label) in entries {
                    match key.parse::<Source>() {
                        Ok(source) if source.label() == label => {
                            names.insert(source);
                        }
                        _ => fail(path, Problem::Unknown),
                    }
                }
            }
        },
    }
    let path = path.with_extension("json.unassigned");
    match fs::read(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => fail(&path, e.into()),
        Ok(data) => match from_slice::<Vec<String>>(&data).attach() {
            Err(e) => fail(&path, Problem::Expected(e)),
            Ok(labels) => {
                for label in labels {
                    match Source::from_label(&label) {
                        Ok(source) => unassigned.push(source.label()),
                        Err(problem) => fail(&path, problem),
                    }
                }
            }
        },
    }
}

fn read_journal(
    file: &fs::DirEntry,
    source: Source,
    session: &Run<'_>,
    objects: &mut HashMap<ContentDigest, u64>,
) -> Result<(u128, Vec<Problem>), Problem> {
    if !file.file_type()?.is_file() || file.metadata()?.len() > JOURNAL_LIMIT {
        return Err(Problem::File);
    }
    let mut data = Zeroizing::new(fs::read(file.path())?);
    if !source.private() {
        return Ok(journal(&data, None));
    }
    let raw =
        open_metrics(session, &source.to_string(), &mut data).map_err(Problem::Authentication)?;
    Ok(journal(raw, Some(objects)))
}

fn measure(
    directory: &Path,
    source: Source,
    session: &Run<'_>,
    objects: &mut HashMap<ContentDigest, u64>,
    issues: &mut Vec<Failure>,
) -> MeasuredSource {
    let key = source.to_string();
    let root = directory.join(&key);
    let label = source.label();
    let start = issues.len();
    let mut fail = |path: &Path, problem| {
        issues.push(Failure {
            label: label.clone(),
            path: path.into(),
            problem,
        })
    };
    let mut files = 0usize;
    let mut bytes = 0u128;
    let extension = if source.private() { "enc" } else { "jsonl" };
    if root.is_symlink() {
        fail(&root, Problem::File)
    } else {
        match fs::read_dir(&root) {
            Err(e) => fail(&root, e.into()),
            Ok(entries) => {
                for entry in entries {
                    let file = match entry {
                        Ok(file) => file,
                        Err(e) => {
                            fail(&root, e.into());
                            continue;
                        }
                    };
                    let path = file.path();
                    if !path.extension().is_some_and(|ext| ext == extension) {
                        continue;
                    }
                    // 只区分缺失、唯一和重复。
                    files = files.saturating_add(1);
                    match read_journal(&file, source, session, objects) {
                        Ok((count, problems)) => {
                            if let Some(next) = bytes.checked_add(count) {
                                bytes = next;
                            } else {
                                fail(&path, Problem::Overflow);
                            }
                            for problem in problems {
                                fail(&path, problem)
                            }
                        }
                        Err(problem) => fail(&path, problem),
                    }
                }
            }
        }
    }
    if source.private() && files > 1 {
        fail(&root, Problem::Duplicate);
        bytes = 0;
    }
    if files == 0 {
        fail(&root, Problem::Missing);
    }
    MeasuredSource {
        key,
        label,
        bytes,
        complete: issues.len() == start,
    }
}

pub fn run(
    directory: &Path,
    expected: Option<&Path>,
    output: &Path,
    ctx: &Inputs,
    repo: Option<Repository>,
) -> Result<(), BuilderError> {
    let session = Run::new(ctx, repo, None).map_err(MetricsError::Key)?;
    let mut issues = Vec::new();
    let mut names = BTreeSet::new();
    let mut unassigned = Vec::new();
    if let Some(path) = expected {
        expected_sources(path, &mut names, &mut unassigned, &mut issues);
    }
    let mut fail = |problem| {
        issues.push(Failure {
            label: "计量目录".into(),
            path: directory.into(),
            problem,
        })
    };
    match fs::read_dir(directory) {
        Err(e) => fail(e.into()),
        Ok(entries) => {
            for entry in entries {
                let item = match entry {
                    Ok(item) => item,
                    Err(e) => {
                        fail(e.into());
                        continue;
                    }
                };
                match item.file_type() {
                    Err(e) => fail(e.into()),
                    Ok(kind) if kind.is_dir() => {
                        match item.file_name().to_string_lossy().parse::<Source>() {
                            Ok(source) => {
                                names.insert(source);
                            }
                            Err(problem) => fail(problem),
                        }
                    }
                    Ok(_) => {}
                }
            }
        }
    }
    if names.is_empty() && unassigned.is_empty() {
        fail(Problem::Empty);
    }
    let mut sources = Vec::new();
    let mut objects = HashMap::new();
    let mut total = 0u128;
    let mut index_bytes = 0u128;
    let mut private_bytes = 0u128;
    for source in names {
        let measured = measure(directory, source, &session, &mut objects, &mut issues);
        let mut accumulate = |value: &mut u128| {
            if let Some(next) = value.checked_add(measured.bytes) {
                *value = next;
            } else {
                issues.push(Failure {
                    label: source.label(),
                    path: directory.join(&measured.key),
                    problem: Problem::Overflow,
                });
            }
        };
        accumulate(&mut total);
        if source.private() {
            accumulate(&mut private_bytes);
        }
        if source.stage == Stage::Publish {
            accumulate(&mut index_bytes);
        }
        sources.push(measured);
    }
    let duplicate_bytes = if issues.is_empty() {
        let unique = objects
            .values()
            .copied()
            .map(u128::from)
            .try_fold(0u128, u128::checked_add);
        match unique.and_then(|size| private_bytes.checked_sub(size)) {
            Some(value) => Some(value),
            None => {
                issues.push(Failure {
                    label: "私有上传量".into(),
                    path: directory.into(),
                    problem: Problem::Inconsistent,
                });
                None
            }
        }
    } else {
        None
    };
    let complete = issues.is_empty();
    let uploads = Uploads {
        bytes: total,
        index_bytes: complete.then_some(index_bytes),
        duplicate_bytes,
        distinct_bodies: complete.then_some(objects.len()),
        sources,
        unassigned,
        issues: &issues,
        complete,
    };
    let report = Report {
        measured_at: timestamp::precise_z(UtcDateTime::now()),
        uploads,
    };
    fs::write(output, to_vec_pretty(&report)?)?;
    if let Some(issues) = Failures::from_vec(issues) {
        return Err(MetricsError::Incomplete(issues).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixcache_ghcr::InvalidRequestId;

    #[test]
    fn rejects_invalid_request_ids_at_construction_and_during_decoding() {
        assert!(matches!(
            RequestId::try_from("bad/id".to_owned()),
            Err(InvalidRequestId { .. })
        ));
        assert!(matches!(
            from_slice::<RequestId>(br#""bad/id""#),
            Err(JsonError::Schema { .. })
        ));
    }

    #[test]
    fn rejects_extensions_corrupt_timelines_and_unknown_versions() {
        let data = br#"{"event":"journal","version":1,"extra":true}
{"event":"journal","version":2}
{"event":"begin","id":"bad"}
{"event":"journal","version":1}
{"event":"begin","id":"a"}
{"event":"end","id":"a","body_bytes":2,"timeline":[[2,1],[1,1]]}
{"event":"end","id":"a","body_bytes":0,"timeline":[[1,18446744073709551615],[2,1]]}
{"event":"end","id":"a","body_bytes":2,"timeline":[[1,1],[2,1]]}"#;
        let (total, issues) = journal(data, None);
        assert_eq!(total, 2);
        assert!(matches!(
            issues.as_slice(),
            [
                Problem::Record { line: 1, .. },
                Problem::Version(2),
                Problem::Order(3),
                Problem::TimeOrder(6),
                Problem::TimelineSize(7)
            ]
        ));
    }

    #[test]
    fn retries_and_truncated_records() {
        let data = br#"{"event":"journal","version":1}
{"event":"begin","id":"first"}
{"event":"end","id":"first","body_bytes":12,"timeline":[[20,12]]}
{"event":"begin","id":"retry"}
{"event":"end","id":"retry","body_bytes":25,"timeline":[[20,25]]}"#;
        let (bytes, issues) = journal(data, None);
        assert_eq!(bytes, 37);
        assert!(issues.is_empty());
        let (bytes, issues) = journal(data.split_last().unwrap().1, None);
        assert_eq!(bytes, 12);
        assert_eq!(issues.len(), 2);
        assert!(
            !journal(&[data.as_slice(), b"\n", data].concat(), None)
                .1
                .is_empty()
        );
    }

    #[test]
    fn invalid_events_preserve_independent_requests() {
        let data = br#"{"event":"journal","version":1}
{"event":"begin","id":"first"}
{"event":"begin","id":"second"}
{"event":"end","id":"first","body_bytes":2,"body_bytes":20}
{"event":"end","id":"second","body_bytes":4,"timeline":[[20,4]]}
{"event":"future","id":"private-name"}"#;
        let (bytes, issues) = journal(data, None);
        assert_eq!(bytes, 4);
        assert!(matches!(
            issues.as_slice(),
            [
                Problem::Record { line: 4, .. },
                Problem::Record { line: 6, .. },
                Problem::Interrupted(2)
            ]
        ));
    }

    #[test]
    fn names_and_public_labels_share_the_platform_and_attempt() {
        let key = "nixcache-upload-build-aarch64-darwin-attempt-2";
        let parsed = key.parse::<Source>().unwrap();
        assert_eq!(parsed.to_string(), key);
        assert_eq!(Source::from_label(&parsed.label()).unwrap(), parsed);
        for invalid in [
            "nixcache-upload-build-other-attempt-1",
            "nixcache-upload-gc-attempt-0",
            "private-name",
            "../outside",
        ] {
            assert!(invalid.parse::<Source>().is_err());
        }
    }
}
