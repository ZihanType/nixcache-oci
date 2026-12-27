//! 将后台核实的裁定和实际上传分开保留在本轮内存中。磁盘明细不能授权路径。
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Write,
    time::Duration,
};

use futures_util::{StreamExt, stream};
use nixcache_core::{IndexEntry, NarDigest};
use serde::{Deserialize, Serialize};
use serde_json::to_vec;
use tokio::{
    sync::mpsc::{Receiver, Sender, channel},
    time::sleep,
    try_join,
};

use super::{AuthorizedOutput, BuildSession, ProxyError, now};
use crate::{
    metadata::{MetadataError, REUSE_WINDOW},
    nix::{ParallelExportConfig, STORE_PATH_BATCH_SIZE},
    publish::{LARGE_NAR, Publication, PublishError, Publisher},
};

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Summary {
    pub(super) started_at_ms: u128,
    pub(super) finished_at_ms: u128,
    pub(super) rejected: usize,
    #[serde(skip)]
    pub(super) uploaded: HashMap<String, Box<IndexEntry>>,
    #[serde(skip)]
    pub(super) attempts: HashMap<String, Option<Publication>>,
    #[serde(skip)]
    pub(super) rejected_paths: HashSet<String>,
    deferred: usize,
    pending: usize,
    published: usize,
    official: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Outcome {
    Published,
    Official,
    Pending,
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
    entry: Option<Box<IndexEntry>>,
    #[serde(skip)]
    confirmed: Option<Publication>,
}

fn append(file: &mut File, data: &impl Serialize) -> Result<(), ProxyError> {
    let mut line = to_vec(data).map_err(|_| BuildSession)?;
    line.push(b'\n');
    file.write_all(&line).map_err(|_| BuildSession)
}

async fn record(mut entries: Receiver<Record>, mut file: File) -> Result<Summary, ProxyError> {
    let mut summary = Summary::default();
    while let Some(entry) = entries.recv().await {
        append(&mut file, &entry)?;
        if let Some(uploaded) = entry.entry {
            summary.uploaded.insert(entry.path.clone(), uploaded);
        }
        // 保留没有成功裁定的尝试，用于区分补漏与首次登记已有路径。
        summary.attempts.insert(entry.path.clone(), entry.confirmed);
        match entry.outcome {
            Outcome::Deferred => summary.deferred += 1,
            Outcome::Rejected => {
                summary.rejected_paths.insert(entry.path);
                summary.rejected = summary.rejected_paths.len();
            }
            Outcome::Pending => summary.pending += 1,
            Outcome::Published => summary.published += 1,
            Outcome::Official => summary.official += 1,
        }
    }
    Ok(summary)
}

pub(super) async fn consume(
    mut events: Receiver<AuthorizedOutput>,
    mut report: File,
    records: File,
    publisher: &Publisher,
) -> Result<Summary, ProxyError> {
    let (small, ordinary) = channel(STORE_PATH_BATCH_SIZE);
    let (large, bulky) = channel(STORE_PATH_BATCH_SIZE);
    let (proof, proofs) = channel(STORE_PATH_BATCH_SIZE);
    let (done, results) = channel(STORE_PATH_BATCH_SIZE);
    let route = async move {
        while let Some(event) = events.recv().await {
            append(&mut report, &event)?;
            // 复用登记与官方证明一般无需传输正文，不能让大 NAR 的排队拖延本机已有的证明。
            let queue = if event.official || event.covered {
                &proof
            } else if event.item.nar_size >= LARGE_NAR {
                &large
            } else {
                &small
            };
            queue.send(event).await.map_err(|_| BuildSession)?;
        }
        Ok(())
    };
    // 每台机器单独给大归档保留一路，不能让它占满全部导出槽位。并发依据见 Worker README。
    let (_, _, _, _, summary) = try_join!(
        route,
        upload(proofs, publisher, REUSE_WINDOW, done.clone()),
        upload(
            ordinary,
            publisher,
            ParallelExportConfig::default_concurrency(),
            done.clone()
        ),
        upload(bulky, publisher, 1, done),
        record(results, records),
    )?;
    Ok(summary)
}

async fn upload(
    mut events: Receiver<AuthorizedOutput>,
    publisher: &Publisher,
    concurrency: usize,
    done: Sender<Record>,
) -> Result<(), ProxyError> {
    let mut uploads = stream::poll_fn(move |cx| events.poll_recv(cx))
        .map(|event| publish(event, publisher))
        .buffer_unordered(concurrency);
    while let Some(result) = uploads.next().await {
        done.send(result?).await.map_err(|_| BuildSession)?;
    }
    Ok(())
}

async fn publish(event: AuthorizedOutput, publisher: &Publisher) -> Result<Record, ProxyError> {
    let started_at_ms = now()?;
    let path = event.item.path.clone();
    let mut uploaded = None;
    let mut original = None;
    let mut uploaded_at_ms = None;
    // 归档传输只在连接中断、限流和服务故障时重试。与导出器共用两次重试上限。
    let mut backoff = [2, 4].into_iter();
    let prepared = loop {
        // 额外的官方签名不取消图内产物补传原私有归档的资格。图外只允许本地官方证明。
        let attempt = if event.in_graph {
            publisher.prepare_item(event.item.clone(), true).await
        } else {
            publisher.prepare_official(&event.item).await
        };
        if matches!(attempt, Err(PublishError::Archive))
            && let Some(seconds) = backoff.next()
        {
            sleep(Duration::from_secs(seconds)).await;
            continue;
        }
        break attempt;
    };
    let result = match prepared {
        Ok((expected, item)) => {
            if let Some(entry) = item.uploaded() {
                // 即使随后提交的响应丢失，也不能将这次上传改记为收尾命中。
                uploaded = Some(entry.nar_digest.clone());
                original = Some(entry);
                uploaded_at_ms = Some(now()?);
            }
            publisher.submit(expected, item).await
        }
        Err(error) => Err(error),
    };
    let outcome = match &result {
        Ok(Publication::Pending(_)) => Outcome::Pending,
        Ok(Publication::Official(_)) => Outcome::Official,
        Ok(Publication::Published(_)) => Outcome::Published,
        Err(PublishError::Archive | PublishError::Metadata(MetadataError::Unavailable)) => {
            Outcome::Deferred
        }
        Err(_) => Outcome::Rejected,
    };
    Ok(Record {
        built: event.built,
        path,
        observed_at_ms: event.observed_at_ms,
        covered: event.covered,
        started_at_ms,
        uploaded_at_ms,
        uploaded,
        finished_at_ms: now()?,
        outcome,
        entry: original,
        confirmed: result
            .ok()
            .filter(|state| !matches!(state, Publication::Pending(_))),
    })
}
