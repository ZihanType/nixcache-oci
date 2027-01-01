//! 请求只归入发起时的阶段。资源键仅在内存中用于去重，不能进入公开结果。
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Phase {
    Startup,
    Build,
    Finish,
    Unknown,
    Renewal,
    Freeze,
    Restore,
    Verify,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Requests {
    failed: usize,
    retries: usize,
    wait_ms: u128,
    write: usize,
    manifest: usize,
    manifest_unique: Option<usize>,
    head: usize,
    head_unique: Option<usize>,
    download: usize,
    download_unique: Option<usize>,
}

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::Path,
};

use error2::prelude::*;
use nixcache_core::json::from_slice;

use crate::{BuilderError, error::builder_error, metrics::metrics_error};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Manifest,
    Head,
    Download,
    Write,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    at: u64,
    kind: Kind,
    key: Option<String>,
    status: Option<u16>,
    #[serde(rename = "ms")]
    _ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum WaitKind {
    Wait,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    #[serde(rename = "kind")]
    _kind: WaitKind,
    at: u64,
    ms: u64,
    retry: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Event {
    Wait(Wait),
    Request(Request),
}

#[derive(Default)]
struct Resources<'a> {
    count: usize,
    missing: bool,
    keys: HashSet<&'a str>,
}

impl<'a> Resources<'a> {
    fn add(&mut self, key: Option<&'a str>) -> Result<(), BuilderError> {
        increment(&mut self.count).attach()?;
        if let Some(key) = key.filter(|key| !key.is_empty()) {
            self.keys.insert(key);
        } else {
            self.missing = true;
        }
        Ok(())
    }

    /// `None` 表示缺失资源键，仍保留该类别请求总次数。
    fn unique(&self) -> Option<usize> {
        (!self.missing).then_some(self.keys.len())
    }
}

#[derive(Default)]
struct Counter<'a> {
    failed: usize,
    retries: usize,
    wait_ms: u128,
    writes: usize,
    manifest: Resources<'a>,
    head: Resources<'a>,
    download: Resources<'a>,
}

fn increment(count: &mut usize) -> Result<(), BuilderError> {
    *count = count
        .checked_add(1)
        .context(metrics_error::Overflow2)
        .context(builder_error::Metrics2)?;
    Ok(())
}

impl<'a> Counter<'a> {
    fn add(&mut self, event: &'a Event) -> Result<(), BuilderError> {
        match event {
            Event::Wait(wait) => {
                self.wait_ms = self
                    .wait_ms
                    .checked_add(u128::from(wait.ms))
                    .context(metrics_error::Overflow2)
                    .context(builder_error::Metrics2)?;
                if wait.retry {
                    increment(&mut self.retries).attach()?;
                }
            }
            Event::Request(request) => {
                // 无响应或 HTTP 客户端、服务端错误才计一次失败，重试另计。
                if request.status.is_none_or(|status| status >= 400) {
                    increment(&mut self.failed).attach()?;
                }
                let key = request.key.as_deref();
                match request.kind {
                    Kind::Manifest => self.manifest.add(key).attach()?,
                    Kind::Head => self.head.add(key).attach()?,
                    Kind::Download => self.download.add(key).attach()?,
                    Kind::Write => increment(&mut self.writes).attach()?,
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Requests {
        Requests {
            failed: self.failed,
            retries: self.retries,
            wait_ms: self.wait_ms,
            write: self.writes,
            manifest: self.manifest.count,
            manifest_unique: self.manifest.unique(),
            head: self.head.count,
            head_unique: self.head.unique(),
            download: self.download.count,
            download_unique: self.download.unique(),
        }
    }
}

#[must_use]
pub(crate) struct Operations {
    pub(crate) total: Requests,
    pub(crate) phases: BTreeMap<Phase, Requests>,
}

pub(crate) fn collect(
    file: &Path,
    phase: impl Fn(u64) -> Phase,
) -> Result<Operations, BuilderError> {
    let raw = fs::read(file).context(builder_error::Io2)?;
    let events = raw
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| from_slice::<Event>(line).context(builder_error::Json2))
        .collect::<Result<Vec<_>, _>>()
        .attach()?;
    if events.is_empty() {
        return metrics_error::Operations2
            .fail()
            .context(builder_error::Metrics2);
    }
    let mut total = Counter::default();
    let mut phases = BTreeMap::<Phase, Counter>::new();
    for event in &events {
        let at = match event {
            Event::Wait(wait) => wait.at,
            Event::Request(request) => request.at,
        };
        total.add(event).attach()?;
        phases.entry(phase(at)).or_default().add(event).attach()?;
    }
    Ok(Operations {
        total: total.finish(),
        phases: phases
            .into_iter()
            .map(|(phase, counts)| (phase, counts.finish()))
            .collect(),
    })
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Startup => "代理准备",
            Self::Build => "Nix 构建",
            Self::Finish => "收尾",
            Self::Unknown => "时间边界未知",
            Self::Renewal => "回执核对及续期",
            Self::Freeze => "冻结",
            Self::Restore => "只读恢复",
            Self::Verify => "验收",
        }
    }
}

pub(crate) fn rows(total: Option<&Requests>, phases: Option<&BTreeMap<Phase, Requests>>) -> String {
    let (Some(total), Some(phases)) = (total, phases) else {
        return "GHCR 请求计量未知。".to_owned();
    };
    let mut output = String::from(
        "|阶段|清单|正文检查|下载|写请求|非成功响应|重试次数|显式等待|\n|---|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    let unique = |n: Option<usize>| n.map_or_else(|| "未知".to_owned(), |n| n.to_string());
    for (name, row) in phases
        .iter()
        .map(|(p, r)| (p.label(), r))
        .chain([("总计", total)])
    {
        output.push_str(&format!(
            "|{name}|{}/{}|{}/{}|{}/{}|{}|{}|{}|{} ms|\n",
            row.manifest,
            unique(row.manifest_unique),
            row.head,
            unique(row.head_unique),
            row.download,
            unique(row.download_unique),
            row.write,
            row.failed,
            row.retries,
            row.wait_ms
        ));
    }
    output.push_str("\n清单、正文检查和下载分别列请求次数 / 不同资源数。重试按实际退避次数计，显式等待按请求累加，含标签回读等待。");
    output
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn summaries_deduplicate_across_phases_and_exclude_resource_keys() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("operations.private");
        fs::write(
            &file,
            br#"{"at":1,"kind":"manifest","key":"private","status":200,"ms":1}
{"at":2,"kind":"head","key":"private","status":503,"ms":1}
{"at":3,"kind":"wait","retry":true,"ms":250}
{"at":4,"kind":"head","key":"private","status":200,"ms":1}
{"at":5,"kind":"wait","retry":false,"ms":50}"#,
        )
        .unwrap();
        let data = collect(
            &file,
            |at| if at < 4 { Phase::Build } else { Phase::Finish },
        )
        .unwrap();
        assert_eq!(
            data.total,
            Requests {
                failed: 1,
                retries: 1,
                wait_ms: 300,
                write: 0,
                manifest: 1,
                manifest_unique: Some(1),
                head: 2,
                head_unique: Some(1),
                download: 0,
                download_unique: Some(0),
            }
        );
        assert_eq!(data.phases[&Phase::Build].wait_ms, 250);
        assert!(!rows(Some(&data.total), Some(&data.phases)).contains("private"));
        for invalid in [
            r#"{"at":5,"kind":"wait","retry":false,"ms":50,"ms":10}"#,
            "",
            r#"{"at":5,"kind":"next","ms":50}"#,
        ] {
            fs::write(&file, invalid).unwrap();
            assert!(collect(&file, |_| Phase::Verify).is_err());
        }
    }
}
