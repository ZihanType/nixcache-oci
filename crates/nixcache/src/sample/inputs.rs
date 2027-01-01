//! 观测文件均由本次构建写入。仅代理会话内的准备记录能证明构建前已有的路径。
use std::{
    collections::{HashMap, HashSet},
    fs,
    num::NonZeroU64,
    path::Path,
};

use error2::prelude::*;
use nixcache_core::{NarDigest, RunAttempt, StoreHash, StorePath, json::from_slice};
use serde::Deserialize;

use crate::{BuilderError, error::builder_error, metrics::metrics_error, stage::read};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Delivery {
    pub(super) archive: NarDigest,
    pub(super) stored: NonZeroU64,
    pub(super) verified: bool,
    pub(super) covered: bool,
    pub(super) served: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Preparation {
    pub(super) before: HashSet<StorePath>,
    pub(super) traversal_ms: u64,
    pub(super) index_ms: u64,
    pub(super) index_entries: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Reconciliation {
    pub(super) memory: HashSet<StoreHash>,
    pub(super) remote: HashSet<StoreHash>,
    pub(super) fallback: HashSet<StoreHash>,
    pub(super) official_lookups: HashSet<StoreHash>,
    pub(super) sibling_candidates: Option<HashSet<StoreHash>>,
    pub(super) scope_ms: u64,
    pub(super) closure_ms: u64,
    pub(super) reconcile_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum CopySource {
    Proxy,
    External,
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Evidence {
    pub(super) started_at_ms: Option<u64>,
    pub(super) finished_at_ms: Option<u64>,
    pub(super) status: Option<i32>,
    #[serde(default)]
    pub(super) copies: HashMap<StorePath, CopySource>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Outcome {
    Prepared,
    Official,
    Deferred,
    Rejected,
}

// 日志只投影本机构建和候选核实的证据，正文身份由回执和归档计量交叉核实。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Record {
    path: StorePath,
    built: bool,
    observed_at_ms: u64,
    finished_at_ms: u64,
    outcome: Outcome,
}

impl Record {
    /// `None` 表示后台没有成功核实候选。补漏完成前的失败尝试不能贡献核实时间。
    pub(super) fn latency(&self) -> Option<u64> {
        if self.outcome == Outcome::Prepared {
            self.finished_at_ms.checked_sub(self.observed_at_ms)
        } else {
            None
        }
    }
}

pub(super) fn records(path: &Path) -> Result<HashMap<StorePath, Record>, BuilderError> {
    let bytes = fs::read(path).context(builder_error::Io2)?;
    let mut records = HashMap::new();
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let record: Record = from_slice(line).context(builder_error::Json2)?;
        if record.built {
            records.insert(record.path.clone(), record);
        }
    }
    Ok(records)
}

// 计时仅消费边界，代理排空时的失败数和注册结果由各自的业务操作处理。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Times {
    pub(super) started_at_ms: Option<u64>,
    pub(super) finished_at_ms: Option<u64>,
}

impl Times {
    /// `None` 表示记录缺少边界或系统时钟回拨，保留独立测得的其他耗时。
    pub(super) fn duration(&self) -> Option<u64> {
        self.finished_at_ms?.checked_sub(self.started_at_ms?)
    }
}

#[derive(Deserialize)]
struct Proxy {
    attempt: RunAttempt,
    #[serde(flatten)]
    times: Times,
}

pub(super) fn proxy(path: &Path, attempt: RunAttempt) -> Result<Times, BuilderError> {
    let data: Proxy = read(path).attach()?;
    if data.attempt != attempt {
        return metrics_error::Timing2
            .fail()
            .context(builder_error::Metrics2);
    }
    Ok(data.times)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Registration {
    #[serde(flatten)]
    pub(super) times: Times,
    pub(super) discovery_at_ms: Option<u64>,
    pub(super) discovered_at_ms: Option<u64>,
    pub(super) evaluated_at_ms: Option<u64>,
    pub(super) selected_at_ms: Option<u64>,
}
