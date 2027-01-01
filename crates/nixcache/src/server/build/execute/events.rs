//! Nix 的内部 JSON 只用于观测，不参与签名授权。原始字节单独加密。
use super::now;
use crate::server::{ProxyError, error::proxy_error};
use error2::prelude::*;
use nixcache_core::{StorePath, json::from_slice, public_notice};
use serde::{Deserialize, Serialize, de::IgnoredAny};
use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU16,
    time::Instant,
};

// Nix libutil/logging.hh 的 ActivityType 和 ResultType 是独立编号空间。
// 对应 actCopyPath、actBuild 和 resSetPhase，未知编号不产生复用证据。
const COPY_PATH: u32 = 100;
const BUILD: u32 = 105;
const SET_PHASE: u32 = 104;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Start,
    Stop,
    Result,
    Msg,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Field {
    Text(String),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
struct Event {
    action: Action,
    id: Option<u64>,
    #[serde(rename = "type")]
    kind: Option<u32>,
    #[serde(default)]
    fields: Vec<Field>,
    msg: Option<String>,
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Origin {
    Proxy,
    External,
    Unknown,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Build,
    Download,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Phase {
    name: String,
    at_ms: u128,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Activity {
    id: String,
    kind: Kind,
    path: StorePath,
    started_at_ms: u128,
    finished_at_ms: Option<u128>,
    duration_ms: Option<u128>,
    phases: Vec<Phase>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Timing {
    started_at_ms: u128,
    finished_at_ms: Option<u128>,
    pub(super) complete: bool,
    activities: Vec<Activity>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Evidence {
    started_at_ms: u128,
    finished_at_ms: Option<u128>,
    status: Option<i32>,
    copies: BTreeMap<StorePath, Origin>,
}

struct Active {
    index: usize,
    start: Instant,
    origin: Option<Origin>,
}

pub(super) struct Events {
    proxy: String,
    running: HashMap<u64, Option<Active>>,
    pub(super) timing: Timing,
    pub(super) evidence: Evidence,
}

impl Events {
    pub(super) fn new(port: NonZeroU16, started_at_ms: u128) -> Self {
        Self {
            proxy: format!("http://127.0.0.1:{port}"),
            running: HashMap::new(),
            timing: Timing {
                started_at_ms,
                finished_at_ms: None,
                complete: true,
                activities: Vec::new(),
            },
            evidence: Evidence {
                started_at_ms,
                finished_at_ms: None,
                status: None,
                copies: BTreeMap::new(),
            },
        }
    }

    pub(super) fn observe(&mut self, line: &[u8]) -> Result<(), ProxyError> {
        let Some(payload) = line.strip_prefix(b"@nix ") else {
            return Ok(());
        };
        let event: Event = from_slice(payload).context(proxy_error::Json2)?;
        if matches!(event.action, Action::Msg) {
            if let Some(text) = event.msg {
                for line in text.lines() {
                    plan(line);
                }
            }
            return Ok(());
        }
        if matches!(event.action, Action::Other) {
            return Ok(());
        }
        let Some(id) = event.id else {
            self.timing.complete = false;
            return Ok(());
        };
        match event.action {
            Action::Start => {
                let origin = match (event.kind, event.fields.as_slice()) {
                    (Some(COPY_PATH), [_, Field::Text(source), Field::Text(dest), ..])
                        if (source.starts_with("https://") || source.starts_with("http://"))
                            && matches!(
                                dest.as_str(),
                                "local" | "local://" | "daemon" | "daemon://" | "auto" | ""
                            ) =>
                    {
                        Some(if source.trim_end_matches('/') == self.proxy {
                            Origin::Proxy
                        } else {
                            Origin::External
                        })
                    }
                    _ => None,
                };
                let mut record = None;
                if event.kind == Some(BUILD) || origin.is_some() {
                    if let Some(Field::Text(raw)) = event.fields.first() {
                        let path = StorePath::parse(raw).context(proxy_error::Input2)?;
                        record = Some(Active {
                            index: self.timing.activities.len(),
                            start: Instant::now(),
                            origin,
                        });
                        self.timing.activities.push(Activity {
                            id: id.to_string(),
                            kind: if origin.is_some() {
                                Kind::Download
                            } else {
                                Kind::Build
                            },
                            path,
                            started_at_ms: now().attach()?,
                            finished_at_ms: None,
                            duration_ms: None,
                            phases: Vec::new(),
                        });
                    } else {
                        self.timing.complete = false;
                    }
                }
                if self.running.insert(id, record).is_some() {
                    self.timing.complete = false;
                    self.running.insert(id, None);
                }
            }
            Action::Stop => match self.running.remove(&id) {
                None => self.timing.complete = false,
                Some(None) => {}
                Some(Some(active)) => {
                    let activity = &mut self.timing.activities[active.index];
                    activity.finished_at_ms = Some(now().attach()?);
                    activity.duration_ms = Some(active.start.elapsed().as_millis());
                    if let Some(origin) = active.origin {
                        self.evidence
                            .copies
                            .entry(activity.path.clone())
                            .and_modify(|old| {
                                if *old != origin {
                                    *old = Origin::Unknown
                                }
                            })
                            .or_insert(origin);
                    }
                }
            },
            Action::Result => {
                if event.kind == Some(SET_PHASE)
                    && let Some(Some(active)) = self.running.get(&id)
                {
                    if let Some(Field::Text(name)) = event.fields.first() {
                        self.timing.activities[active.index].phases.push(Phase {
                            name: name.clone(),
                            at_ms: now().attach()?,
                        });
                    } else {
                        self.timing.complete = false;
                    }
                }
            }
            Action::Msg | Action::Other => {}
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, status: Option<i32>, end: Option<u128>) {
        self.timing.finished_at_ms = end;
        self.timing.complete &= end.is_some()
            && self
                .timing
                .activities
                .iter()
                .all(|a| a.duration_ms.is_some());
        self.evidence.finished_at_ms = end;
        self.evidence.status = status;
    }
}

// 只交付 Nix 计划中可解析的数量与单位。拒绝路径、额外文字和不可见控制字符。
fn size(text: &str) -> bool {
    let Some((value, unit)) = text.split_once(' ') else {
        return false;
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    matches!(unit, "B" | "KiB" | "MiB" | "GiB" | "TiB" | "PiB" | "EiB")
        && value.split_once('.').map_or_else(
            || digits(value),
            |(whole, fraction)| digits(whole) && digits(fraction),
        )
}
fn plan(line: &str) {
    let (n, action) = if let Some(action) = line.strip_prefix("this ") {
        (1, action)
    } else if let Some((count, action)) =
        line.strip_prefix("these ").and_then(|s| s.split_once(' '))
        && let Ok(n) = count.parse::<u64>()
    {
        (n, action)
    } else {
        return;
    };
    if matches!(
        action,
        "derivation will be built:" | "derivations will be built:"
    ) {
        public_notice!("[计划] 需构建 {n} 项");
    } else if let Some(suffix) = action
        .strip_prefix("path will be fetched")
        .or_else(|| action.strip_prefix("paths will be fetched"))
    {
        if suffix == ":" {
            public_notice!("[计划] 需下载 {n} 条路径");
        } else if let Some((download, unpacked)) = suffix
            .strip_prefix(" (")
            .and_then(|s| s.strip_suffix(" unpacked):"))
            .and_then(|s| s.split_once(" download, "))
            && size(download)
            && size(unpacked)
        {
            public_notice!("[计划] 需下载 {n} 条路径，下载 {download}，解包 {unpacked}");
        }
    }
}
