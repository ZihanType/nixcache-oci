//! 构建代理的预检与发布只合并元数据。每个调用等待自己的结果，归档从不进入此队列。
use std::time::Duration;

use nixcache_core::metadata::{
    BATCH_LIMIT, BatchError, BatchItem, BatchResult, PublicationBatch, PublicationState,
};
use tokio::{
    spawn,
    sync::{
        mpsc::{Receiver, Sender, channel},
        oneshot,
    },
    time::{Instant, sleep, timeout_at},
};

use super::{
    MetadataClient,
    MetadataError::{self, Conflict, Unauthorized, Unavailable},
};

// 仅在已有成品或预检时起算，后续到达不会重置期限。取值依据见 Worker README 的本地测量。
const WAIT: Duration = Duration::from_millis(20);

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

async fn run(mut queue: Receiver<Request>, client: MetadataClient) {
    while let Some(first) = queue.recv().await {
        let mut items = vec![first.item];
        let mut replies = vec![first.reply];
        while items.len() < BATCH_LIMIT {
            let Ok(Some(next)) = timeout_at(first.deadline, queue.recv()).await else {
                break;
            };
            items.push(next.item);
            replies.push(next.reply);
        }
        let batch = PublicationBatch {
            identity: client.identity.clone(),
            items,
        };
        let submit = || client.call::<Vec<BatchResult>>("/v1/batch", "publish", &batch);
        // 丢失成功响应只重交原批次。D1 按操作去重，绝不重新导出归档。
        let response = match submit().await {
            Err(Unavailable) => {
                sleep(Duration::from_millis(250)).await;
                submit().await
            }
            outcome => outcome,
        };
        let results = match response {
            Ok(results) if results.len() == replies.len() => results,
            other => {
                let error = other.err().unwrap_or(Unavailable);
                for reply in replies {
                    let _ = reply.send(Err(error));
                }
                continue;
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
}
