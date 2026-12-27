//! 构建代理的预检与发布只合并元数据。每个调用等待自己的结果，归档从不进入此队列。
use std::time::Duration;

use futures_util::{StreamExt, stream};
use nixcache_core::metadata::{
    BATCH_LIMIT, BatchError, BatchItem, BatchResult, PublicationBatch, PublicationState, Route,
};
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

// 仅在已有成品或预检时起算，后续到达不会重置期限。取值依据见 Worker README 的本地测量。
const WAIT: Duration = Duration::from_millis(20);

// 允许一批重试或等待响应时，独立产物仍可完成一批。单批上限和 Worker 预算不变。
const BATCHES: usize = 2;
pub(crate) const PUBLICATION_WINDOW: usize = BATCH_LIMIT * BATCHES;

type Decision = Result<PublicationState, MetadataError>;

struct Request {
    item: BatchItem,
    deadline: Instant,
    reply: oneshot::Sender<Decision>,
}

#[derive(Clone)]
pub(super) struct Queue(Sender<Request>);

impl Queue {
    pub(super) fn start(client: MetadataClient) -> Self {
        let (sender, receiver) = channel(BATCH_LIMIT);
        spawn(run(receiver, client));
        Self(sender)
    }

    pub(super) async fn send(&self, item: BatchItem) -> Decision {
        let (reply, response) = oneshot::channel();
        self.0
            .send(Request {
                item,
                deadline: Instant::now() + WAIT,
                reply,
            })
            .await
            .map_err(|_| Unavailable)?;
        response.await.map_err(|_| Unavailable)?
    }
}

async fn run(queue: Receiver<Request>, client: MetadataClient) {
    let batches = stream::unfold(queue, |mut queue| async move {
        let first = queue.recv().await?;
        let deadline = first.deadline;
        let mut requests = vec![first];
        while requests.len() < BATCH_LIMIT {
            let Ok(Some(next)) = timeout_at(deadline, queue.recv()).await else {
                break;
            };
            requests.push(next);
        }
        Some((requests, queue))
    });
    batches
        .for_each_concurrent(BATCHES, |batch| dispatch(&client, batch))
        .await;
}

async fn dispatch(client: &MetadataClient, requests: Vec<Request>) {
    let (items, replies): (_, Vec<_>) = requests.into_iter().map(|r| (r.item, r.reply)).unzip();
    let batch = PublicationBatch {
        identity: client.identity.clone(),
        items,
    };
    let response = client.call::<Vec<BatchResult>>(Route::Batch, &batch).await;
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
            BatchError::Denied => Unauthorized,
            BatchError::Conflict => Conflict,
            BatchError::Unavailable => Unavailable,
        }));
    }
}
