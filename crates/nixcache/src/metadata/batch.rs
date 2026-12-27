//! 构建代理的预检与发布只合并元数据。每个调用等待自己的结果，归档从不进入此队列。
use std::time::Duration;

use futures_util::{StreamExt, stream};
use nixcache_core::metadata::{
    BATCH_LIMIT, BatchError, BatchItem, BatchResult, BuildIdentity, Prepare, PublicationBatch,
    PublicationState, REUSE_LIMIT, ReuseBatch, Route,
};
use serde_json::to_vec;
use tokio::{
    spawn,
    sync::{
        mpsc::{Receiver, Sender, channel},
        oneshot,
    },
    time::{Instant, timeout_at},
};

use super::{
    MetadataClient,
    MetadataError::{self, Conflict, Unauthorized, Unavailable},
};

// 仅在已有成品或预检时起算，后续到达不会重置期限。取值依据见 Worker README 的实测。
const WAIT: Duration = Duration::from_millis(20);
const REUSE_WAIT: Duration = Duration::from_millis(5);

// 云端复测中，增加复用在途批次可减少长往返下的收尾等待。新产物保持原发布上限。
const BATCHES: usize = 2;
const REUSE_BATCHES: usize = 4;
// 只在所有后台任务结束后扩大收尾预检窗口，不改变每批规模、发布或传输并发。
const CAPTURE_BATCHES: usize = 8;
pub(crate) const CAPTURE_WINDOW: usize = REUSE_LIMIT * CAPTURE_BATCHES;
pub(crate) const PUBLICATION_WINDOW: usize = BATCH_LIMIT * BATCHES;
pub(crate) const REUSE_WINDOW: usize = REUSE_LIMIT * REUSE_BATCHES;

type Decision = Result<PublicationState, MetadataError>;

struct Request<T> {
    item: T,
    deadline: Instant,
    reply: oneshot::Sender<Decision>,
}

#[derive(Clone)]
pub(super) struct Queue {
    pub(super) reuse: Group<Prepare>,
    pub(super) publish: Group<BatchItem>,
}

pub(super) struct Group<T>(Sender<Request<T>>, Duration);

impl<T> Clone for Group<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), self.1)
    }
}

impl Queue {
    pub(super) fn start(client: MetadataClient) -> Self {
        // 复用与新发布各自成批。核对大量已知路径时不挤占即时发布的请求窗口。
        let (publish, submissions) = channel(BATCH_LIMIT);
        let publisher = client.clone();
        spawn(run(submissions, BATCH_LIMIT, BATCHES, async move |items| {
            let batch = PublicationBatch {
                identity: publisher.identity.clone(),
                items,
            };
            publisher.call(Route::Batch, &batch).await
        }));
        Self {
            publish: Group(publish, WAIT),
            reuse: Self::reuse_group(client, REUSE_BATCHES),
        }
    }

    pub(super) fn capture(&mut self, client: MetadataClient) {
        self.reuse = Self::reuse_group(client, CAPTURE_BATCHES);
    }

    fn reuse_group(client: MetadataClient, batches: usize) -> Group<Prepare> {
        let (reuse, checks) = channel(REUSE_LIMIT);
        spawn(run(checks, REUSE_LIMIT, batches, async move |items| {
            let batch = ReuseBatch {
                identity: client.identity.clone(),
                batch_id: BuildIdentity::input_hash(&to_vec(&items).map_err(|_| Unavailable)?),
                items,
            };
            client.call(Route::Reuse, &batch).await
        }));
        Group(reuse, REUSE_WAIT)
    }
}

impl<T> Group<T> {
    pub(super) async fn send(&self, item: T) -> Decision {
        let (reply, response) = oneshot::channel();
        self.0
            .send(Request {
                item,
                deadline: Instant::now() + self.1,
                reply,
            })
            .await
            .map_err(|_| Unavailable)?;
        response.await.map_err(|_| Unavailable)?
    }
}

async fn run<T>(
    queue: Receiver<Request<T>>,
    limit: usize,
    concurrency: usize,
    send: impl AsyncFn(Vec<T>) -> Result<Vec<BatchResult>, MetadataError>,
) {
    let batches = stream::unfold(queue, |mut queue| async move {
        let first = queue.recv().await?;
        let deadline = first.deadline;
        let mut requests = vec![first];
        while requests.len() < limit {
            let Ok(Some(next)) = timeout_at(deadline, queue.recv()).await else {
                break;
            };
            requests.push(next);
        }
        Some((requests, queue))
    });
    batches
        .for_each_concurrent(concurrency, |batch| async {
            let (items, replies): (_, Vec<_>) =
                batch.into_iter().map(|r| (r.item, r.reply)).unzip();
            dispatch(replies, send(items).await);
        })
        .await;
}

fn dispatch(
    replies: Vec<oneshot::Sender<Decision>>,
    response: Result<Vec<BatchResult>, MetadataError>,
) {
    let results = match response {
        Ok(results) if results.len() == replies.len() => results,
        other => {
            let error = other.err().unwrap_or(Unavailable);
            for reply in replies {
                let _ = reply.send(Err(error));
            }
            return;
        }
    };
    for (reply, result) in replies.into_iter().zip(results) {
        let _ = reply.send(result.map_err(|error| match error {
            BatchError::Recheck => MetadataError::Recheck,
            BatchError::Denied => Unauthorized,
            BatchError::Conflict => Conflict,
            BatchError::Unavailable => Unavailable,
        }));
    }
}
