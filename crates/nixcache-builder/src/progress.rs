//! 发布进度直接写到 stdout，不受 tracing 过滤影响；其他命令默认关闭，保留机器输出。
use std::{
    future::Future,
    io::{Write, stdout},
    sync::Mutex,
    time::{Duration, Instant},
};

use futures_util::{Stream, StreamExt, TryStreamExt};
use tokio::time::{MissedTickBehavior, interval};

// 每百项报告一次，并每 15 秒报告当前数量，兼顾日志体积和慢请求时的可见性。
const REPORT_BATCH: usize = 100;
const HEARTBEAT: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(crate) struct Progress {
    prefix: &'static str,
    output: Option<Mutex<Box<dyn Write + Send>>>,
}

impl Progress {
    pub(crate) fn stdout() -> Self {
        Self::with_writer(stdout())
    }

    pub(crate) fn gc_stdout() -> Self {
        Self {
            prefix: "回收进度",
            ..Self::stdout()
        }
    }

    fn with_writer(output: impl Write + Send + 'static) -> Self {
        Self {
            prefix: "发布进度",
            output: Some(Mutex::new(Box::new(output))),
        }
    }

    fn report(&self, stage: &Stage<'_>, status: &str) {
        self.message(&stage.line(status));
    }

    pub(crate) fn message(&self, message: &str) {
        let Some(output) = &self.output else { return };
        if let Ok(mut output) = output.lock() {
            // 日志写入失败不能中断生产索引提交，也不应覆盖原始发布错误。
            let _ = writeln!(output, "[{}] {message}", self.prefix);
            let _ = output.flush();
        }
    }

    pub(crate) async fn wait<T, E>(
        &self,
        label: &str,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        if self.output.is_none() {
            return operation.await;
        }
        let mut stage = Stage::new(label, 1);
        self.report(&stage, "开始");
        let mut heartbeat = interval(HEARTBEAT);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        heartbeat.tick().await;
        tokio::pin!(operation);
        loop {
            tokio::select! {
                result = &mut operation => {
                    if result.is_ok() {
                        stage.completed = 1;
                        self.report(&stage, "完成");
                    } else {
                        self.report(&stage, "失败");
                    }
                    return result;
                }
                _ = heartbeat.tick() => self.report(&stage, "进行中"),
            }
        }
    }

    pub(crate) async fn collect<T, E>(
        &self,
        label: &str,
        total: usize,
        items: impl Stream<Item = Result<T, E>>,
    ) -> Result<Vec<T>, E> {
        self.collect_every(label, total, items, HEARTBEAT).await
    }

    async fn collect_every<T, E>(
        &self,
        label: &str,
        total: usize,
        items: impl Stream<Item = Result<T, E>>,
        period: Duration,
    ) -> Result<Vec<T>, E> {
        if self.output.is_none() {
            return items.try_collect().await;
        }
        let mut stage = Stage::new(label, total);
        self.report(&stage, "开始");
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
                        stage.completed += 1;
                        if stage.completed.is_multiple_of(REPORT_BATCH) && stage.completed < total {
                            self.report(&stage, "进行中");
                        }
                    }
                    Some(Err(error)) => {
                        self.report(&stage, "失败");
                        return Err(error);
                    }
                    None => {
                        self.report(&stage, "完成");
                        return Ok(results);
                    }
                },
                _ = heartbeat.tick() => self.report(&stage, "进行中"),
            }
        }
    }
}

struct Stage<'a> {
    label: &'a str,
    total: usize,
    completed: usize,
    started: Instant,
}

impl<'a> Stage<'a> {
    fn new(label: &'a str, total: usize) -> Self {
        Self {
            label,
            total,
            completed: 0,
            started: Instant::now(),
        }
    }

    fn line(&self, status: &str) -> String {
        let ratio = if self.total == 0 {
            "无待处理项".to_string()
        } else {
            format!("{:.1}%", self.completed as f64 * 100.0 / self.total as f64)
        };
        format!(
            "{}：{}/{}（{}），{}，已用时 {} 秒",
            self.label,
            self.completed,
            self.total,
            ratio,
            status,
            self.started.elapsed().as_secs()
        )
    }
}

#[cfg(test)]
mod tests {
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
            .collect("NAR 清单", 3, stream::iter([Ok(1), Err("原始错误")]))
            .await;
        assert_eq!(result, Err("原始错误"));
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
                Err(io::Error::other("日志不可写"))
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
                .wait("失败提交", async { Err::<(), _>("原始错误") })
                .await,
            Err("原始错误")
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
}
