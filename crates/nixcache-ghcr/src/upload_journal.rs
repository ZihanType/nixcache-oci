//! 按 HTTP 客户端实际消费的请求体计量；复用已有 blob 不产生记录，重试分别计量。
use std::{
    fmt,
    fs::OpenOptions,
    io::{self, Write},
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream::BoxStream};
use serde_json::to_string;

use crate::{ContentDigest, TransportError};

#[derive(Clone)]
pub(super) struct UploadJournal(Arc<Inner>);
struct Inner {
    output: Mutex<Box<dyn Write + Send>>,
    prefix: String,
    sequence: AtomicU64,
    private_metrics: bool,
}
impl fmt::Debug for UploadJournal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadJournal").finish_non_exhaustive()
    }
}
impl UploadJournal {
    pub(super) fn open(path: &Path, private_metrics: bool) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        Self::from_writer(Box::new(options.open(path)?), private_metrics)
    }

    fn from_writer(output: Box<dyn Write + Send>, private_metrics: bool) -> io::Result<Self> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let journal = Self(Arc::new(Inner {
            output: Mutex::new(output),
            prefix: format!("{}-{nonce}", std::process::id()),
            sequence: AtomicU64::new(0),
            private_metrics,
        }));
        journal.write("{\"event\":\"journal\",\"version\":1}\n")?;
        Ok(journal)
    }

    fn write(&self, line: &str) -> io::Result<()> {
        let mut output = self
            .0
            .output
            .lock()
            .map_err(|_| io::Error::other("上传计量文件锁损坏"))?;
        output.write_all(line.as_bytes())?;
        output.flush()
    }

    pub(super) fn wrap(
        &self,
        inner: BoxStream<'static, Result<Bytes, TransportError>>,
        identity: Option<ContentDigest>,
    ) -> io::Result<BoxStream<'static, Result<Bytes, TransportError>>> {
        let id = format!(
            "{}-{}",
            self.0.prefix,
            self.0.sequence.fetch_add(1, Ordering::Relaxed)
        );
        let extra = identity
            .map(|digest| format!(r#","object":"{digest}""#))
            .unwrap_or_default();
        if self
            .write(&format!("{{\"event\":\"begin\",\"id\":\"{id}\"{extra}}}\n"))
            .is_err()
        {
            eprintln!("警告：无法记录上传开始时间");
            return Ok(inner);
        }
        Ok(CountingStream {
            inner,
            journal: self.clone(),
            id,
            bytes: 0,
            timeline: Vec::new(),
            finished: false,
        }
        .boxed())
    }

    pub(super) fn bytes(
        &self,
        bytes: Bytes,
    ) -> io::Result<BoxStream<'static, Result<Bytes, TransportError>>> {
        // 仅构建和统一发布显式启用。完整请求体的身份只允许写入随后加密的计量附件。
        let identity = self
            .0
            .private_metrics
            .then(|| ContentDigest::from_bytes(&bytes));
        // 以 64 KB 切片，避免连接失败时把整块尚未消费的 NAR 误算为已交给 HTTP 客户端。
        let chunks = futures_util::stream::unfold((bytes, 0), |(bytes, offset)| async move {
            if offset == bytes.len() {
                return None;
            }
            let end = (offset + 64 * 1024).min(bytes.len());
            Some((Ok(bytes.slice(offset..end)), (bytes, end)))
        });
        self.wrap(chunks.boxed(), identity)
    }
}
struct CountingStream {
    inner: BoxStream<'static, Result<Bytes, TransportError>>,
    journal: UploadJournal,
    id: String,
    bytes: u64,
    timeline: Vec<(u128, u64)>,
    finished: bool,
}
impl CountingStream {
    fn finish(&mut self) -> io::Result<()> {
        if !self.finished {
            self.finished = true;
            self.journal.write(&format!(
                "{{\"event\":\"end\",\"id\":\"{}\",\"body_bytes\":{},\"timeline\":{}}}\n",
                self.id,
                self.bytes,
                to_string(&self.timeline)?
            ))?;
        }
        Ok(())
    }
}
impl Stream for CountingStream {
    type Item = Result<Bytes, TransportError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                // 同毫秒的分块合并，跨越构建结束时刻的请求只把已消费部分计入构建期间。
                let n = bytes.len() as u64;
                self.bytes += n;
                if let Ok(elapsed) = SystemTime::now().duration_since(UNIX_EPOCH) {
                    let ms = elapsed.as_millis();
                    match self.timeline.last_mut() {
                        Some((at, total)) if *at == ms => *total += n,
                        _ => self.timeline.push((ms, n)),
                    }
                }
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(None) => {
                if self.finish().is_err() {
                    eprintln!("警告：上传计量日志不完整");
                }
                Poll::Ready(None)
            }
            other => other,
        }
    }
}
impl Drop for CountingStream {
    fn drop(&mut self) {
        // 强制终止或写入失败会缺少 end；报告端必须显示计量不完整，不能当作零上传。
        let _ = self.finish();
    }
}
#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use bytes::Bytes;
    use futures_util::StreamExt;
    use serde_json::Value;

    use super::UploadJournal;
    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);
    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Output {
        fn events(&self) -> Vec<Value> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }
    #[tokio::test]
    async fn counts_consumed_chunks_and_retries_without_content() {
        let output = Output::default();
        let journal = UploadJournal::from_writer(Box::new(output.clone()), false).unwrap();
        for _ in 0..2 {
            let mut body = journal.bytes(Bytes::from(vec![42; 100_000])).unwrap();
            assert_eq!(body.next().await.unwrap().unwrap().len(), 65_536);
            drop(body);
        }
        let events = output.events();
        let ends: Vec<_> = events
            .iter()
            .filter(|event| event["event"] == "end")
            .collect();
        assert_eq!(ends.len(), 2);
        assert_eq!(
            ends.iter()
                .map(|event| event["body_bytes"].as_u64().unwrap())
                .sum::<u64>(),
            131_072
        );
        assert_ne!(ends[0]["id"], ends[1]["id"]);
        for entry in ends {
            assert_eq!(entry["timeline"][0][1], 65_536);
            assert!(entry["timeline"][0][0].is_u64());
        }
    }
    #[tokio::test]
    async fn empty_journal_is_valid_zero_and_stream_counts_only_successful_chunks() {
        let output = Output::default();
        let journal = UploadJournal::from_writer(Box::new(output.clone()), false).unwrap();
        assert_eq!(output.events().len(), 1);
        let stream = futures_util::stream::iter(vec![
            Ok(Bytes::from_static(b"abc")),
            Err(io::Error::other("断流").into()),
        ])
        .boxed();
        let mut stream = journal.wrap(stream, None).unwrap();
        assert!(stream.next().await.unwrap().is_ok());
        assert!(stream.next().await.unwrap().is_err());
        drop(stream);
        assert_eq!(output.events().last().unwrap()["body_bytes"], 3);
    }
    #[tokio::test]
    async fn journal_failure_does_not_break_upload() {
        struct Limited(usize);
        impl Write for Limited {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0 = self
                    .0
                    .checked_sub(1)
                    .ok_or_else(|| io::Error::other("日志已满"))?;
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for limit in [1, 2] {
            let journal = UploadJournal::from_writer(Box::new(Limited(limit)), false).unwrap();
            let mut stream = journal.bytes(Bytes::from_static(b"abc")).unwrap();
            assert_eq!(stream.next().await.unwrap().unwrap(), "abc");
            assert!(stream.next().await.is_none());
        }
    }

    #[test]
    fn rejects_unwritable_journal_before_upload() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("只读"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(UploadJournal::from_writer(Box::new(Broken), false).is_err());
    }
}
