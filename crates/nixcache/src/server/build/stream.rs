//! 将后台核实的裁定和实际上传分开保留在本轮内存中。磁盘明细不能授权路径。
use crate::nix::diagnostic::Decision;
use crate::server::ServerCause;
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Write,
};

use futures_util::{StreamExt, stream};
use nixcache_core::NarDigest;
use serde::{Deserialize, Serialize};
use serde_json::to_vec;
use tokio::{
    sync::mpsc::{Receiver, Sender, channel, error::TrySendError},
    try_join,
};

use super::{
    AuthorizedOutput, BuildError, ProxyError,
    graph::Role,
    now,
    upload::{
        ArchiveSize::{self, Large, Small},
        Candidate, Failure, Prepared, Uploader,
    },
};
use crate::nix::{STORE_PATH_BATCH_SIZE, diagnostic::Cause, exporter::ExportPhase};

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Summary {
    pub(super) started_at_ms: u128,
    pub(super) finished_at_ms: u128,
    pub(super) rejected: usize,
    #[serde(skip)]
    pub(super) attempts: HashMap<String, Option<Prepared>>,
    #[serde(skip)]
    pub(super) rejected_paths: HashSet<String>,
    deferred: usize,
    prepared: usize,
    official: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Outcome {
    Prepared,
    Official,
    Deferred,
    Rejected,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    built: bool,
    path: String,
    covered: bool,
    observed_at_ms: u128,
    started_at_ms: u128,
    uploaded_at_ms: Option<u128>,
    finished_at_ms: u128,
    uploaded: Option<NarDigest>,
    outcome: Outcome,
    #[serde(skip)]
    confirmed: Option<Prepared>,
}

fn append(file: &mut File, data: &impl Serialize) -> Result<(), ProxyError> {
    let mut line = to_vec(data)?;
    line.push(b'\n');
    file.write_all(&line).map_err(ProxyError::Io)
}

async fn record(mut entries: Receiver<Record>, mut file: File) -> Result<Summary, ProxyError> {
    let mut summary = Summary::default();
    while let Some(entry) = entries.recv().await {
        append(&mut file, &entry)?;
        // 保留没有成功裁定的尝试，用于区分补漏与首次登记已有路径。
        summary.attempts.insert(entry.path.clone(), entry.confirmed);
        match entry.outcome {
            Outcome::Deferred => summary.deferred += 1,
            Outcome::Rejected => {
                summary.rejected_paths.insert(entry.path);
                summary.rejected = summary.rejected_paths.len();
            }
            Outcome::Prepared => summary.prepared += 1,
            Outcome::Official => summary.official += 1,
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
            append(&mut report, &event)?;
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
                Err(TrySendError::Closed(_)) => return Err(BuildError::RecordClosed.into()),
                Err(TrySendError::Full(event)) => {
                    // 排队失败并未消耗导出次数。收尾仍按原预算核实该路径。
                    uploader.failures.record(
                        ExportPhase::Background,
                        0,
                        Decision::Defer,
                        Cause::queue_full(name),
                        &event.item.path,
                    );
                    let deferred = outcome(event, now()?, Err(Failure::Retry))?;
                    overflow
                        .send(deferred)
                        .await
                        .map_err(|_| BuildError::RecordClosed)?;
                }
            }
        }
        Ok(())
    };
    // 每台机器单独给大归档保留一路，不能让它占满全部导出槽位。本地证明也只保留一批在途结果。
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
        done.send(result?)
            .await
            .map_err(|_| BuildError::RecordClosed)?;
    }
    Ok(())
}

async fn prepare(event: AuthorizedOutput, uploader: &Uploader) -> Result<Record, ProxyError> {
    let started_at_ms = now()?;
    let role = if event.in_graph {
        Role::Selected
    } else {
        Role::Outside
    };
    let result = uploader
        .prepare(&event.item, role, ExportPhase::Background)
        .await;
    outcome(event, started_at_ms, result)
}

fn outcome(
    event: AuthorizedOutput,
    started_at_ms: u128,
    result: Result<Prepared, Failure>,
) -> Result<Record, ProxyError> {
    let mut uploaded = None;
    let outcome = match &result {
        Ok(Prepared {
            candidate: Candidate::Private(stored),
            sent,
        }) => {
            if *sent {
                uploaded = Some(stored.entry.nar_digest.clone());
            }
            Outcome::Prepared
        }
        Ok(Prepared {
            candidate: Candidate::Official { .. },
            ..
        }) => Outcome::Official,
        Err(Failure::Retry) => Outcome::Deferred,
        Err(Failure::Reject) => Outcome::Rejected,
    };
    Ok(Record {
        built: event.built,
        path: event.item.path.clone(),
        observed_at_ms: event.observed_at_ms,
        covered: event.covered,
        started_at_ms,
        uploaded_at_ms: uploaded.as_ref().map(|_| now()).transpose()?,
        uploaded,
        finished_at_ms: now()?,
        outcome,
        confirmed: result.ok(),
    })
}
