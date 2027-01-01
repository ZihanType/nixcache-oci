//! 将后台核实的裁定和实际上传分开保留在本轮内存中。磁盘明细不能授权路径。
use crate::nix::diagnostic::Decision;
use crate::server::ServerCause;
use crate::server::error::build_error;
use crate::server::error::proxy_error;
use error2::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Write,
};

use futures_util::{StreamExt, stream};
use nixcache_core::{NarDigest, StorePath};
use serde::Serialize;
use serde_json::to_vec;
use tokio::{
    sync::mpsc::{Receiver, Sender, channel, error::TrySendError},
    try_join,
};

use super::{
    AuthorizedOutput, ProxyError,
    graph::Role,
    now,
    upload::{
        ArchiveSize::{self, Large, Small},
        Failure, Prepared, Uploader,
    },
};
use crate::nix::{STORE_PATH_BATCH_SIZE, diagnostic::Cause, exporter::ExportPhase};

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Summary {
    pub(super) started_at_ms: u128,
    pub(super) finished_at_ms: u128,
    pub(super) rejected: usize,
    #[serde(skip)]
    pub(super) attempts: HashMap<StorePath, Option<Prepared>>,
    #[serde(skip)]
    pub(super) rejected_paths: HashSet<StorePath>,
    deferred: usize,
    prepared: usize,
    official: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum Outcome {
    Prepared,
    Official,
    Deferred,
    Rejected,
}

// 进程内只保留实际裁定。上传时间、摘要和日志标签从同一次裁定派生。
struct Record {
    built: bool,
    path: StorePath,
    covered: bool,
    observed_at_ms: u128,
    started_at_ms: u128,
    finished_at_ms: u128,
    result: Result<Prepared, Failure>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LogEntry<'a> {
    built: bool,
    path: &'a str,
    covered: bool,
    observed_at_ms: u128,
    started_at_ms: u128,
    finished_at_ms: u128,
    uploaded_at_ms: Option<u128>,
    uploaded: Option<&'a NarDigest>,
    outcome: Outcome,
}

impl Record {
    fn log(&self) -> LogEntry<'_> {
        let (outcome, uploaded) = match &self.result {
            Ok(Prepared::Private { candidate, sent }) => (
                Outcome::Prepared,
                sent.then_some(&candidate.entry.nar_digest),
            ),
            Ok(Prepared::Official { .. }) => (Outcome::Official, None),
            Err(Failure::Retry) => (Outcome::Deferred, None),
            Err(Failure::Reject) => (Outcome::Rejected, None),
        };
        LogEntry {
            built: self.built,
            path: &self.path,
            covered: self.covered,
            observed_at_ms: self.observed_at_ms,
            started_at_ms: self.started_at_ms,
            finished_at_ms: self.finished_at_ms,
            uploaded_at_ms: uploaded.map(|_| self.finished_at_ms),
            uploaded,
            outcome,
        }
    }
}

fn append(file: &mut File, data: &impl Serialize) -> Result<(), ProxyError> {
    let mut line = to_vec(data).context(proxy_error::Encode2)?;
    line.push(b'\n');
    file.write_all(&line).context(proxy_error::Io2)
}

async fn record(mut entries: Receiver<Record>, mut file: File) -> Result<Summary, ProxyError> {
    let mut summary = Summary::default();
    while let Some(entry) = entries.recv().await {
        let log = entry.log();
        append(&mut file, &log).attach()?;
        let outcome = log.outcome;
        // 保留没有成功裁定的尝试，用于区分补漏与首次登记已有路径。
        #[expect(
            clippy::disallowed_methods,
            reason = "失败已记入日志并由下方的 outcome 区分拒绝和延后，补漏表只复用成功裁定"
        )]
        let prepared = entry.result.ok();
        summary.attempts.insert(entry.path.clone(), prepared);
        match outcome {
            Outcome::Deferred => {
                summary.deferred = summary
                    .deferred
                    .checked_add(1)
                    .context(build_error::CountOverflow2)
                    .context(proxy_error::Build2)?
            }
            Outcome::Rejected => {
                summary.rejected_paths.insert(entry.path);
                summary.rejected = summary.rejected_paths.len();
            }
            Outcome::Prepared => {
                summary.prepared = summary
                    .prepared
                    .checked_add(1)
                    .context(build_error::CountOverflow2)
                    .context(proxy_error::Build2)?
            }
            Outcome::Official => {
                summary.official = summary
                    .official
                    .checked_add(1)
                    .context(build_error::CountOverflow2)
                    .context(proxy_error::Build2)?
            }
        }
    }
    Ok(summary)
}

pub(super) async fn consume(
    mut events: Receiver<AuthorizedOutput>,
    mut report: File,
    records: File,
    uploader: &Uploader,
) -> Result<Summary, ProxyError> {
    let (small, ordinary) = channel(STORE_PATH_BATCH_SIZE);
    let (large, bulky) = channel(STORE_PATH_BATCH_SIZE);
    let (proof, proofs) = channel(STORE_PATH_BATCH_SIZE);
    let (done, results) = channel(STORE_PATH_BATCH_SIZE);
    let overflow = done.clone();
    let route = async move {
        while let Some(event) = events.recv().await {
            append(&mut report, &event).attach()?;
            // 复用登记与官方证明一般无需传输正文，不能让大 NAR 的排队拖延本机已有的证明。
            let (name, queue) = if event.official || event.covered {
                (ServerCause::Proof, &proof)
            } else {
                match ArchiveSize::of(&event.item) {
                    Large => (ServerCause::Large, &large),
                    Small => (ServerCause::Small, &small),
                }
            };
            // 任何一类排满都只把该路径留给收尾。仍记录来源，不能阻塞其他有空位的队列。
            match queue.try_send(event) {
                Ok(()) => {}
                Err(TrySendError::Closed(_)) => {
                    return Err(build_error::RecordClosed2
                        .build()
                        .context(proxy_error::Build2));
                }
                Err(TrySendError::Full(event)) => {
                    // 排队失败并未消耗导出次数。收尾仍按原预算核实该路径。
                    uploader.failures.record(
                        ExportPhase::Background,
                        0,
                        Decision::Defer,
                        Cause::queue_full(name),
                        &event.item.path,
                    );
                    let deferred = outcome(event, now().attach()?, Err(Failure::Retry)).attach()?;
                    overflow
                        .send(deferred)
                        .await
                        .map_err(|_| build_error::RecordClosed2.build())
                        .context(proxy_error::Build2)?;
                }
            }
        }
        Ok(())
    };
    // 每台机器单独给大归档保留一路，不能让它占满全部导出槽位。本地证明也只保留一批在途结果。
    #[expect(
        clippy::disallowed_methods,
        reason = "try_join! 在出错时直接返回，宏仅在所有分支成功时用 ok 提取值"
    )]
    let (_, _, _, _, summary) = try_join!(
        route,
        upload(proofs, uploader, STORE_PATH_BATCH_SIZE, done.clone()),
        upload(ordinary, uploader, Small.concurrency(), done.clone()),
        upload(bulky, uploader, Large.concurrency(), done),
        record(results, records),
    )?;
    Ok(summary)
}

async fn upload(
    mut events: Receiver<AuthorizedOutput>,
    uploader: &Uploader,
    concurrency: usize,
    done: Sender<Record>,
) -> Result<(), ProxyError> {
    let mut uploads = stream::poll_fn(move |cx| events.poll_recv(cx))
        .map(|event| prepare(event, uploader))
        .buffer_unordered(concurrency);
    while let Some(result) = uploads.next().await {
        done.send(result.attach()?)
            .await
            .map_err(|_| build_error::RecordClosed2.build())
            .context(proxy_error::Build2)?;
    }
    Ok(())
}

async fn prepare(event: AuthorizedOutput, uploader: &Uploader) -> Result<Record, ProxyError> {
    let started_at_ms = now().attach()?;
    let role = if event.in_graph {
        Role::Selected
    } else {
        Role::Outside
    };
    let result = uploader
        .prepare(&event.item, role, ExportPhase::Background)
        .await;
    outcome(event, started_at_ms, result).attach()
}

fn outcome(
    event: AuthorizedOutput,
    started_at_ms: u128,
    result: Result<Prepared, Failure>,
) -> Result<Record, ProxyError> {
    Ok(Record {
        built: event.built,
        path: event.item.path.clone(),
        observed_at_ms: event.observed_at_ms,
        covered: event.covered,
        started_at_ms,
        finished_at_ms: now().attach()?,
        result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_unsuccessful_attempt_never_records_an_upload() {
        for failure in [Failure::Reject, Failure::Retry] {
            let record = Record {
                built: true,
                path: format!("/nix/store/{}-example", "0".repeat(32))
                    .parse()
                    .unwrap(),
                covered: false,
                observed_at_ms: 1,
                started_at_ms: 2,
                finished_at_ms: 3,
                result: Err(failure),
            };
            let log = record.log();
            assert!(matches!(log.outcome, Outcome::Deferred | Outcome::Rejected));
            assert!(log.uploaded.is_none() && log.uploaded_at_ms.is_none());
        }
    }
}
