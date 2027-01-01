//! 上传以每次 HTTP 请求实际发送的正文计量，失败尝试和重试分别统计。
mod remote;
mod summary;
mod transfer;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    fmt, fs, io,
    num::TryFromIntError,
    path::{Path, PathBuf},
    str::FromStr,
    time::SystemTimeError,
};

use error2::prelude::*;
use nixcache_core::{
    Repository, RunAttempt, StoreHash, SystemArch, diagnostic,
    json::{JsonError, from_slice, json_error},
    public_warning, timestamp,
};
use nixcache_ghcr::{ContentDigest, UploadRequestId as RequestId};
pub use remote::UploadReport;
pub(crate) use remote::audit_sources;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{to_vec, to_vec_pretty};
use time::UtcDateTime;
use transfer::Window;
pub(crate) use transfer::during_build;
use zeroize::Zeroizing;

use crate::{
    BuilderError,
    artifact::{ArtifactError, Run, open_metrics, write_new},
    diagnostic::render,
    error::{Failures, builder_error},
    inputs::Inputs,
    stage::append,
    workflow::WorkflowError,
};

// 单个计量产物最大 16 MiB，损坏的日志不能无限分配内存。
const JOURNAL_LIMIT: u64 = 16 << 20;

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum MetricsError {
    #[error2(display("计时超过毫秒范围"))]
    ClockRange {
        source: TryFromIntError,
        backtrace: Backtrace,
    },
    #[error2(display("无法确定事件时刻"))]
    Clock {
        source: SystemTimeError,
        backtrace: Backtrace,
    },
    #[error2(display("计量数值溢出"))]
    Overflow { backtrace: Backtrace },
    #[error2(display("阶段起止尝试或时间不符"))]
    Timing { backtrace: Backtrace },
    #[error2(display("阶段缺少请求日志"))]
    Operations { backtrace: Backtrace },
    #[error2(display("归档计量与回执不符，路径散列为 {hash}"))]
    Archive {
        hash: StoreHash,
        backtrace: Backtrace,
    },
    #[error2(display("计量来源映射冲突"))]
    Mapping { backtrace: Backtrace },
    #[error2(display("无法打开计量附件密钥"))]
    Key { source: ArtifactError },
    #[error2(display("上传计量不完整，已保存部分报告{value}"))]
    Incomplete {
        value: Failures<Failure>,
        backtrace: Backtrace,
    },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
enum Problem {
    #[error2(display("无法核对本轮作业或附件"))]
    Github { source: Box<WorkflowError> },
    #[error2(display("计量附件下载失败"))]
    Download { source: Box<WorkflowError> },
    #[error2(display("上传作业或附件归属不符"))]
    Origin { backtrace: Backtrace },
    #[error2(display("上传计量合计溢出"))]
    Overflow { backtrace: Backtrace },
    #[error2(display("独立正文大小超过私有上传量"))]
    Inconsistent { backtrace: Backtrace },
    #[error2(display("无法核对预期计量来源"))]
    Expected { source: JsonError },
    #[error2(display("无法读取计量文件或目录"))]
    Read {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("计量来源无效"))]
    Unknown { backtrace: Backtrace },
    #[error2(display("计量文件类型无效或超过上限"))]
    File { backtrace: Backtrace },
    #[error2(display("计量附件重复"))]
    Duplicate { backtrace: Backtrace },
    #[error2(display("缺少计量文件"))]
    Missing { backtrace: Backtrace },
    #[error2(display("计量附件认证失败"))]
    Authentication { source: ArtifactError },
    #[error2(display("第 {line} 行计量记录无效"))]
    Record { line: usize, source: JsonError },
    #[error2(display("第 {value} 行计量版本无效"))]
    Version { value: usize, backtrace: Backtrace },
    #[error2(display("第 {value} 行时间顺序无效"))]
    TimeOrder { value: usize, backtrace: Backtrace },
    #[error2(display("第 {value} 行分块与实际字节数不符"))]
    TimelineSize { value: usize, backtrace: Backtrace },
    #[error2(display("第 {value} 行缺少请求体身份"))]
    Identity { value: usize, backtrace: Backtrace },
    #[error2(display("第 {value} 行请求编号重复或顺序无效"))]
    Order { value: usize, backtrace: Backtrace },
    #[error2(display("第 {value} 行开始的请求中断"))]
    Interrupted { value: usize, backtrace: Backtrace },
    #[error2(display("缺少计量初始化记录"))]
    Uninitialized { backtrace: Backtrace },
    #[error2(display("没有可核对的计量来源"))]
    Empty { backtrace: Backtrace },
}

#[derive(Debug)]
pub struct Failure {
    label: String,
    problem: Problem,
    // 文件名只在本地排查，公开摘要只显示固定标签和问题分类。
    pub path: PathBuf,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { label, problem, .. } = self;
        write!(f, "{label} {problem}")
    }
}

impl Failure {
    pub(crate) fn trace(&self) -> String {
        format!(
            "{}\n{}",
            self.path.display(),
            self.problem.backtrace().error_message()
        )
    }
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
        let (prefix, n) = raw.rsplit_once("-attempt-").context(problem::Unknown2)?;
        let attempt = n
            .parse::<RunAttempt>()
            .map_err(|_| problem::Unknown2.build())?;
        if n != attempt.to_string() {
            return problem::Unknown2.fail();
        }
        let stage = match prefix {
            "nixcache-upload-prepare" => Stage::Prepare,
            "nixcache-upload-publish" => Stage::Publish,
            "nixcache-upload-gc" => Stage::Gc,
            _ => {
                let system = prefix
                    .strip_prefix("nixcache-upload-build-")
                    .context(problem::Unknown2)?;
                Stage::Build(system.parse().map_err(|_| problem::Unknown2.build())?)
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

#[derive(Deserialize, Serialize)]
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

/// 预览客户端没有写权限，不会打开请求日志。用同一版本头证明它确实执行过。
pub(crate) fn preview_journal(path: &Path) -> Result<(), BuilderError> {
    let mut body = to_vec(&Event::Journal { version: 1 })
        .context(json_error::Encode2)
        .context(builder_error::Json2)?;
    body.push(b'\n');
    write_new(path, &body).context(builder_error::Artifact2)
}

enum Request {
    Started {
        line: usize,
        object: Option<ContentDigest>,
    },
    Finished,
}

/// 升级验收独立复算已认证的请求正文，不能以公开合计代替计量来源。
pub(crate) fn audit_journal(raw: &[u8]) -> Result<u128, MetricsError> {
    let (bytes, issues) = journal(raw, Some(&mut HashMap::new()));
    let failures = issues
        .into_iter()
        .map(|problem| Failure {
            label: "升级验收".into(),
            problem,
            path: PathBuf::new(),
        })
        .collect();
    match Failures::from_vec(failures) {
        Some(value) => metrics_error::Incomplete2 { value }.fail(),
        None => Ok(bytes),
    }
}

fn journal(data: &[u8], objects: Option<&mut HashMap<ContentDigest, u64>>) -> (u128, Vec<Problem>) {
    scan(data, objects, None)
}

fn scan(
    data: &[u8],
    mut objects: Option<&mut HashMap<ContentDigest, u64>>,
    mut window: Option<&mut Window>,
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
                issues.push(source.context(problem::Record2 { line }));
                continue;
            }
        };
        match event {
            Event::Journal { version: 1 } => initialized = true,
            Event::Journal { .. } => {
                initialized = false;
                issues.push(problem::Version2 { value: line }.build());
            }
            _ if !initialized => issues.push(problem::Order2 { value: line }.build()),
            Event::Begin { id, object } => {
                if objects.is_some() && object.is_none() {
                    issues.push(problem::Identity2 { value: line }.build());
                }
                if let Entry::Vacant(slot) = requests.entry(id) {
                    slot.insert(Request::Started { line, object });
                } else {
                    issues.push(problem::Order2 { value: line }.build());
                }
            }
            Event::End {
                id,
                body_bytes,
                timeline,
            } => {
                // 平台样本和整轮计量使用相同的分块约束。损坏请求不能贡献上传字节。
                if !timeline.is_sorted_by_key(|&(at, _)| at) {
                    issues.push(problem::TimeOrder2 { value: line }.build());
                    continue;
                }
                if timeline
                    .iter()
                    .map(|&(_, n)| n)
                    .try_fold(0u64, u64::checked_add)
                    != Some(body_bytes)
                {
                    issues.push(problem::TimelineSize2 { value: line }.build());
                    continue;
                }
                let Some(request @ Request::Started { .. }) = requests.get_mut(&id) else {
                    issues.push(problem::Order2 { value: line }.build());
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
                if let Some(window) = window.as_mut()
                    && body_bytes != 0
                    && let Err(problem) = window.record(&timeline).attach()
                {
                    issues.push(problem);
                }
                if let Some(next) = total.checked_add(u128::from(body_bytes)) {
                    total = next;
                } else {
                    issues.push(problem::Overflow2.build());
                }
            }
        }
    }
    if !initialized {
        issues.push(problem::Uninitialized2.build())
    }
    for request in requests.into_values() {
        if let Request::Started { line, .. } = request {
            issues.push(problem::Interrupted2 { value: line }.build());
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

fn expected_sources(path: &Path, names: &mut BTreeSet<Source>, issues: &mut Vec<Failure>) {
    let mut fail = |path: &Path, problem| {
        issues.push(Failure {
            label: "计量来源".into(),
            path: path.into(),
            problem,
        })
    };
    match fs::read(path) {
        Err(e) => fail(path, e.context(problem::Read2)),
        Ok(bytes) => match from_slice::<BTreeMap<String, String>>(&bytes).attach() {
            Err(e) => fail(path, e.context(problem::Expected2)),
            Ok(entries) => {
                for (key, label) in entries {
                    match key.parse::<Source>() {
                        Ok(source) if source.label() == label => {
                            names.insert(source);
                        }
                        _ => fail(path, problem::Unknown2.build()),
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
    if !file.file_type().context(problem::Read2)?.is_file()
        || file.metadata().context(problem::Read2)?.len() > JOURNAL_LIMIT
    {
        return problem::File2.fail();
    }
    let mut data = Zeroizing::new(fs::read(file.path()).context(problem::Read2)?);
    if !source.private() {
        return Ok(journal(&data, None));
    }
    let raw =
        open_metrics(session, &source.to_string(), &mut data).context(problem::Authentication2)?;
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
        fail(&root, problem::File2.build())
    } else {
        match fs::read_dir(&root) {
            Err(e) => fail(&root, e.context(problem::Read2)),
            Ok(entries) => {
                for entry in entries {
                    let file = match entry {
                        Ok(file) => file,
                        Err(e) => {
                            fail(&root, e.context(problem::Read2));
                            continue;
                        }
                    };
                    let path = file.path();
                    if !path.extension().is_some_and(|ext| ext == extension) {
                        continue;
                    }
                    // 只区分缺失、唯一和重复。
                    files = files.saturating_add(1);
                    match read_journal(&file, source, session, objects).attach() {
                        Ok((count, problems)) => {
                            if let Some(next) = bytes.checked_add(count) {
                                bytes = next;
                            } else {
                                fail(&path, problem::Overflow2.build());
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
        fail(&root, problem::Duplicate2.build());
        bytes = 0;
    }
    if files == 0 {
        fail(&root, problem::Missing2.build());
    }
    MeasuredSource {
        key,
        label,
        bytes,
        complete: issues.len() == start,
    }
}

#[derive(Default)]
struct Sources {
    names: BTreeSet<Source>,
    unassigned: Vec<String>,
    issues: Vec<Failure>,
}

pub fn run(
    directory: &Path,
    expected: Option<&Path>,
    output: &Path,
    ctx: &Inputs,
    repo: Option<Repository>,
) -> Result<(), BuilderError> {
    let session = Run::new(ctx, repo, None)
        .context(metrics_error::Key2)
        .context(builder_error::Metrics2)?;
    let mut issues = Vec::new();
    let mut names = BTreeSet::new();
    if let Some(path) = expected {
        expected_sources(path, &mut names, &mut issues);
    }
    let mut fail = |problem| {
        issues.push(Failure {
            label: "计量目录".into(),
            path: directory.into(),
            problem,
        })
    };
    match fs::read_dir(directory) {
        Err(e) => fail(e.context(problem::Read2)),
        Ok(entries) => {
            for entry in entries {
                let item = match entry {
                    Ok(item) => item,
                    Err(e) => {
                        fail(e.context(problem::Read2));
                        continue;
                    }
                };
                match item.file_type() {
                    Err(e) => fail(e.context(problem::Read2)),
                    Ok(kind) if kind.is_dir() => {
                        match item
                            .file_name()
                            .to_string_lossy()
                            .parse::<Source>()
                            .attach()
                        {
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
    finish(
        directory,
        output,
        &session,
        Sources {
            names,
            issues,
            ..Sources::default()
        },
        None,
    )
    .attach()
}

fn finish(
    directory: &Path,
    output: &Path,
    session: &Run<'_>,
    sources: Sources,
    summary: Option<&Path>,
) -> Result<(), BuilderError> {
    let Sources {
        names,
        unassigned,
        mut issues,
    } = sources;
    if names.is_empty() && unassigned.is_empty() {
        issues.push(Failure {
            label: "计量来源".into(),
            path: directory.to_owned(),
            problem: problem::Empty2.build(),
        });
    }
    let has_private = names.iter().any(|s| s.private());
    let mut sources = Vec::new();
    let mut objects = HashMap::new();
    let mut total = 0u128;
    let mut index_bytes = 0u128;
    let mut private_bytes = 0u128;
    for source in names {
        let measured = measure(directory, source, session, &mut objects, &mut issues);
        let mut accumulate = |value: &mut u128| {
            if let Some(next) = value.checked_add(measured.bytes) {
                *value = next;
            } else {
                issues.push(Failure {
                    label: source.label(),
                    path: directory.join(&measured.key),
                    problem: problem::Overflow2.build(),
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
                    problem: problem::Inconsistent2.build(),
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
    fs::write(
        output,
        to_vec_pretty(&report)
            .context(json_error::Encode2)
            .context(builder_error::Json2)?,
    )
    .context(builder_error::Io2)?;
    if let Some(path) = summary
        && let Err(error) = append(path, &report.uploads.summary(has_private)).attach()
    {
        public_warning!("::warning::已保存上传量报告，写入摘要失败。");
        diagnostic!("上传量摘要失败，{}", render(&error));
        if complete {
            return Err(error);
        }
    }
    if let Some(issues) = Failures::from_vec(issues) {
        public_warning!("::warning::上传计量不完整，请查看运行摘要。");
        return Err(metrics_error::Incomplete2 { value: issues }
            .build()
            .context(builder_error::Metrics2));
    }
    Ok(())
}

impl std::error::Error for Failure {
    /// `None` 表示没有下层来源，这是标准 Error 接口的约定，本类型始终保留原问题。
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.problem)
    }
}

#[cfg(test)]
mod tests {
    use nixcache_ghcr::InvalidRequestId;

    use super::*;

    #[test]
    fn preview_is_a_zero_upload_with_an_initialized_journal() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let file = dir.path().join("gc.jsonl");
        preview_journal(&file).unwrap();
        let (bytes, issues) = journal(&fs::read(&file).unwrap(), None);
        assert_eq!(bytes, 0);
        assert!(issues.is_empty());
        assert!(preview_journal(&file).is_err());
        assert!(!journal(b"", None).1.is_empty());
    }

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
                Problem::Version { value: 2, .. },
                Problem::Order { value: 3, .. },
                Problem::TimeOrder { value: 6, .. },
                Problem::TimelineSize { value: 7, .. }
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
                Problem::Interrupted { value: 2, .. }
            ]
        ));
    }

    #[test]
    fn names_and_public_labels_share_the_platform_and_attempt() {
        let key = "nixcache-upload-build-aarch64-darwin-attempt-2";
        let parsed = key.parse::<Source>().unwrap();
        assert_eq!(parsed.to_string(), key);
        assert_eq!(parsed.label(), "aarch64-darwin 上传（第 2 次运行）");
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
