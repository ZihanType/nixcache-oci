//! 启用进度时，公开消息通过订阅器进入标准错误，命令结果独占标准输出。
use std::{
    fs::OpenOptions,
    future::Future,
    io::Write,
    num::NonZeroU128,
    path::PathBuf,
    time::{Duration, Instant},
};

use futures_util::{Stream, StreamExt, TryStreamExt};
use nixcache_core::{public_notice, widen};
use nixcache_ghcr::{MetadataCacheStats, OciClient, ReqwestTransport};
use serde::Serialize;
use serde_json::to_string;
use tokio::time::{MissedTickBehavior, interval};

use crate::display::{elapsed, format_percent, seconds, tenths};

// 每百项报告一次，并每 15 秒报告当前数量，兼顾日志体积和慢请求时的可见性。
const REPORT_BATCH: usize = 100;
const HEARTBEAT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
enum Status {
    Started,
    Running,
    Completed,
    Failed,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Started => "开始",
            Self::Running => "进行中",
            Self::Completed => "完成",
            Self::Failed => "失败",
        }
    }
}

// 只由内部固定阶段名和计数生成进度，不解析外部命令输出。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressEvent<'a> {
    prefix: &'static str,
    stage: &'a str,
    status: &'static str,
    finished: usize,
    total: usize,
    ms: u128,
    hits: u64,
    misses: u64,
    invalid: u64,
    stored: u64,
    write_errors: u64,
    get: u64,
    head: u64,
    writes: u64,
    deletes: u64,
    retries: u64,
    retry_ms: u64,
    wait_ms: u64,
}

type Reporter = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
pub(crate) struct Progress {
    prefix: &'static str,
    file: Option<PathBuf>,
    output: Option<Reporter>,
    sample: Option<Box<dyn Fn() -> Option<MetadataCacheStats> + Send + Sync>>,
}

impl Progress {
    pub(crate) fn gc() -> Self {
        Self {
            prefix: "回收进度",
            output: Some(Box::new(|line| public_notice!("{line}"))),
            ..Self::default()
        }
    }

    #[cfg(test)]
    fn with_writer(output: impl Write + Send + 'static) -> Self {
        use std::sync::Mutex;
        let writer = Mutex::new(output);
        Self {
            prefix: "发布进度",
            output: Some(Box::new(move |line| {
                if let Ok(mut output) = writer.lock() {
                    let _ = writeln!(output, "{line}");
                    let _ = output.flush();
                }
            })),
            ..Self::default()
        }
    }

    pub(crate) fn with_reader(mut self, reader: OciClient<ReqwestTransport>) -> Self {
        self.sample = Some(Box::new(move || reader.metadata_cache_stats()));
        self
    }

    pub(crate) fn with_file(mut self, file: Option<PathBuf>) -> Self {
        self.file = file;
        self
    }

    /// `None` 表示当前没有统计样本，进度显示仍可继续。
    fn stats(&self) -> Option<MetadataCacheStats> {
        self.sample.as_ref().and_then(|sample| sample())
    }

    fn report(&self, stage: &Stage<'_>, status: Status) {
        let mut line = stage.line(status);
        if matches!(status, Status::Completed | Status::Failed)
            && let Some((before, after)) = stage.baseline.zip(self.stats())
        {
            let delta = after.since(before);
            // 公开进度与加密诊断分流，不解析可能含私有信息的子进程输出。
            if let Some(path) = &self.file
                && let Ok(mut out) = OpenOptions::new().append(true).open(path)
            {
                let event = ProgressEvent {
                    prefix: self.prefix,
                    stage: stage.label,
                    status: status.label(),
                    finished: stage.completed,
                    total: stage.total,
                    ms: stage.started.elapsed().as_millis(),
                    hits: delta.hits,
                    misses: delta.misses,
                    invalid: delta.invalid,
                    stored: delta.stored,
                    write_errors: delta.write_errors,
                    get: delta.get_requests,
                    head: delta.head_requests,
                    writes: delta.write_requests,
                    deletes: delta.delete_requests,
                    retries: delta.retries,
                    retry_ms: delta.retry_wait_millis,
                    wait_ms: delta
                        .requested_wait_millis
                        .saturating_sub(delta.retry_wait_millis),
                };
                if let Ok(line) = to_string(&event) {
                    let _ = writeln!(out, "{line}");
                }
            }
            line.push_str(&format!(
                " | 缓存命中 {}，未命中 {}（无效 {}），写入 {}，写入失败 {} | 调用 GET {} / HEAD {} / 写入 {} / DELETE {} | 重试 {} 次，退避 {} 秒，其他显式等待 {} 秒",
                delta.hits, delta.misses, delta.invalid, delta.stored, delta.write_errors,
                delta.get_requests, delta.head_requests, delta.write_requests, delta.delete_requests,
                delta.retries, seconds(delta.retry_wait_millis),
                seconds(delta.requested_wait_millis.saturating_sub(delta.retry_wait_millis))
            ));
        }
        self.message(&line);
    }

    pub(crate) fn message(&self, message: &str) {
        if let Some(output) = &self.output {
            output(&format!("[{}] {message}", self.prefix));
        }
    }

    pub(crate) async fn wait<T, E>(
        &self,
        label: &'static str,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        if self.output.is_none() {
            return operation.await;
        }
        let mut stage = Stage::new(label, 1, self.stats());
        self.report(&stage, Status::Started);
        let mut heartbeat = interval(HEARTBEAT);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        heartbeat.tick().await;
        tokio::pin!(operation);
        loop {
            tokio::select! {
                result = &mut operation => {
                    if result.is_ok() {
                        stage.completed = 1;
                        self.report(&stage, Status::Completed);
                    } else {
                        self.report(&stage, Status::Failed);
                    }
                    return result;
                }
                _ = heartbeat.tick() => self.report(&stage, Status::Running),
            }
        }
    }

    pub(crate) async fn collect<T, E>(
        &self,
        label: &'static str,
        total: usize,
        items: impl Stream<Item = Result<T, E>>,
    ) -> Result<Vec<T>, E> {
        self.collect_every(label, total, items, HEARTBEAT).await
    }

    async fn collect_every<T, E>(
        &self,
        label: &'static str,
        total: usize,
        items: impl Stream<Item = Result<T, E>>,
        period: Duration,
    ) -> Result<Vec<T>, E> {
        if self.output.is_none() {
            return items.try_collect().await;
        }
        let mut stage = Stage::new(label, total, self.stats());
        self.report(&stage, Status::Started);
        let mut heartbeat = interval(period);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        heartbeat.tick().await;
        let mut results = Vec::with_capacity(total);
        tokio::pin!(items);
        loop {
            tokio::select! {
                item = items.next() => match item {
                    Some(Ok(value)) => {
                        results.push(value);
                        stage.completed = stage.completed.saturating_add(1);
                        if stage.completed.is_multiple_of(REPORT_BATCH) && stage.completed < total {
                            self.report(&stage, Status::Running);
                        }
                    }
                    Some(Err(error)) => {
                        self.report(&stage, Status::Failed);
                        return Err(error);
                    }
                    None => {
                        self.report(&stage, Status::Completed);
                        return Ok(results);
                    }
                },
                _ = heartbeat.tick() => self.report(&stage, Status::Running),
            }
        }
    }
}

struct Stage<'a> {
    label: &'a str,
    total: usize,
    completed: usize,
    started: Instant,
    baseline: Option<MetadataCacheStats>,
}

impl<'a> Stage<'a> {
    fn new(label: &'a str, total: usize, baseline: Option<MetadataCacheStats>) -> Self {
        Self {
            label,
            total,
            completed: 0,
            started: Instant::now(),
            baseline,
        }
    }

    fn line(&self, status: Status) -> String {
        let ratio = match NonZeroU128::new(u128::from(widen(self.total))) {
            None => "无待处理项".to_string(),
            Some(total) => format_percent(tenths(widen(self.completed), total)),
        };
        format!(
            "{}：{}/{}（{}），{}，已用时 {} 秒",
            self.label,
            self.completed,
            self.total,
            ratio,
            status.label(),
            elapsed(self.started.elapsed())
        )
    }
}

#[cfg(test)]
mod tests {
    #[derive(Debug, PartialEq, Eq, strum::Display)]
    enum TestFailure {
        #[strum(to_string = "原始错误")]
        Operation,
        #[strum(to_string = "原始请求错误")]
        Request,
    }

    impl std::error::Error for TestFailure {}
    use std::{
        io::{self, Write},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        task::Poll,
        time::Duration,
    };

    use futures_util::{future::poll_fn, stream};
    use nixcache_ghcr::MetadataCacheStats;

    use super::Progress;

    #[derive(Clone, Default)]
    struct Output {
        bytes: Arc<Mutex<Vec<u8>>>,
        heartbeat: Arc<AtomicBool>,
    }

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.text().contains("进行中") {
                self.heartbeat.store(true, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    impl Output {
        fn text(&self) -> String {
            String::from_utf8(self.bytes.lock().unwrap().clone()).unwrap()
        }
    }

    #[tokio::test]
    async fn batches_completed_work_without_flooding_and_handles_empty_stage() {
        let output = Output::default();
        let progress = Progress::with_writer(output.clone());
        let values = progress
            .collect("NAR 清单", 201, stream::iter((0..201).map(Ok::<_, ()>)))
            .await
            .unwrap();
        assert_eq!(values.len(), 201);
        let text = output.text();
        assert_eq!(text.lines().count(), 4);
        assert!(text.contains("0/201"));
        assert!(text.contains("100/201"));
        assert!(text.contains("200/201"));
        assert!(text.contains("201/201（100.0%），完成"));
        progress
            .collect("空阶段", 0, stream::empty::<Result<(), ()>>())
            .await
            .unwrap();
        assert!(output.text().contains("0/0（无待处理项）"));
    }

    #[tokio::test]
    async fn failed_work_never_claims_full_completion_or_hides_error() {
        let output = Output::default();
        let progress = Progress::with_writer(output.clone());
        let result = progress
            .collect(
                "NAR 清单",
                3,
                stream::iter([Ok(1), Err(TestFailure::Operation)]),
            )
            .await;
        assert_eq!(result, Err(TestFailure::Operation));
        let text = output.text();
        assert!(text.contains("1/3（33.3%），失败"));
        assert!(!text.contains("完成"));
        assert!(!text.contains("原始错误"));
    }

    #[tokio::test]
    async fn unavailable_log_output_does_not_change_operation_result() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::PermissionDenied.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let progress = Progress::with_writer(Broken);
        assert_eq!(
            progress.wait("提交", async { Ok::<_, ()>(42) }).await,
            Ok(42)
        );
        assert_eq!(
            progress
                .wait("失败提交", async {
                    Err::<(), _>(TestFailure::Operation)
                })
                .await,
            Err(TestFailure::Operation)
        );
    }

    #[tokio::test]
    async fn slow_request_reports_heartbeat_without_advancing_completed_count() {
        let output = Output::default();
        let progress = Progress::with_writer(output.clone());
        let seen = output.heartbeat.clone();
        // 只有心跳实际输出后才允许请求完成，不依赖执行器调度速度。
        let operation = poll_fn(move |_| {
            if seen.load(Ordering::Relaxed) {
                Poll::Ready(Ok::<_, ()>(7))
            } else {
                Poll::Pending
            }
        });
        let values = progress
            .collect_every(
                "慢请求",
                1,
                stream::once(operation),
                Duration::from_millis(1),
            )
            .await
            .unwrap();
        assert_eq!(values, [7]);
        let text = output.text();
        assert!(text.contains("0/1（0.0%），进行中"));
        assert!(text.contains("1/1（100.0%），完成"));
    }
    #[tokio::test]
    async fn stage_statistics_exclude_previous_work_and_preserve_failures() {
        let output = Output::default();
        let counters = Arc::new(Mutex::new(MetadataCacheStats {
            hits: 20,
            get_requests: 10,
            ..Default::default()
        }));
        let sampled = counters.clone();
        let mut progress = Progress::with_writer(output.clone());
        progress.sample = Some(Box::new(move || Some(*sampled.lock().unwrap())));
        let result = progress
            .wait("读取索引", async {
                let mut counters = counters.lock().unwrap();
                counters.hits = counters.hits.checked_add(3).unwrap();
                counters.misses = counters.misses.checked_add(1).unwrap();
                counters.invalid = counters.invalid.checked_add(1).unwrap();
                counters.get_requests = counters.get_requests.checked_add(2).unwrap();
                counters.retries = counters.retries.checked_add(1).unwrap();
                counters.retry_wait_millis = counters.retry_wait_millis.checked_add(250).unwrap();
                counters.requested_wait_millis =
                    counters.requested_wait_millis.checked_add(1250).unwrap();
                Err::<(), _>(TestFailure::Request)
            })
            .await;
        assert_eq!(result, Err(TestFailure::Request));
        let text = output.text();
        assert!(text.contains("失败"));
        assert!(text.contains("缓存命中 3，未命中 1（无效 1）"));
        assert!(text.contains("调用 GET 2 / HEAD 0 / 写入 0 / DELETE 0"));
        assert!(text.contains("重试 1 次，退避 0.250 秒，其他显式等待 1.000 秒"));
        assert!(!text.contains("缓存命中 23"));
        assert!(!text.contains("完成"));
        progress
            .collect("后续空阶段", 0, stream::empty::<Result<(), ()>>())
            .await
            .unwrap();
        assert!(output.text().contains("缓存命中 0，未命中 0"));
    }
}
