//! 按 HTTP 客户端实际消费的请求体计量；复用已有 blob 不产生记录，重试分别计量。
use error2::prelude::*;
use nixcache_core::widen;
use nixcache_core::{private_diagnostic, public_warning};
use std::num::TryFromIntError;
use std::{
    fmt,
    fs::OpenOptions,
    io::{self, Write},
    mem,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{SystemTime, SystemTimeError, UNIX_EPOCH},
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream::BoxStream};
use serde::{Deserialize, Serialize};
use serde_json::{Error as EncodeError, to_vec};

use crate::{ContentDigest, TransportError};

/// 写入和回放采用相同的请求身份，编号只使用 ASCII 字母、数字和短横线。
#[must_use]
#[derive(Debug, Clone, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct UploadRequestId(String);

#[derive(Debug, Error2)]
#[error2(display("上传请求编号无效"), vis(pub(crate)))]
pub struct InvalidRequestId {
    backtrace: Backtrace,
}

impl TryFrom<String> for UploadRequestId {
    type Error = InvalidRequestId;
    fn try_from(raw: String) -> Result<Self, Self::Error> {
        if raw.is_empty() || !raw.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
            return InvalidRequestId2.fail();
        }
        Ok(Self(raw))
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(into = "u8", try_from = "u8")]
pub(super) struct JournalVersion;

impl From<JournalVersion> for u8 {
    fn from(_: JournalVersion) -> Self {
        // 上传计量日志的唯一支持版本。
        1
    }
}

#[derive(Debug, Error2)]
#[error2(display("不支持上传计量日志版本 {value}"), vis(pub(crate)))]
pub(super) struct InvalidVersion {
    value: u8,
    backtrace: Backtrace,
}

impl TryFrom<u8> for JournalVersion {
    type Error = InvalidVersion;
    fn try_from(raw: u8) -> Result<Self, Self::Error> {
        if raw != u8::from(Self) {
            return InvalidVersion2 { value: raw }.fail();
        }
        Ok(Self)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum UploadEvent {
    Journal {
        version: JournalVersion,
    },
    Begin {
        id: UploadRequestId,
        #[serde(skip_serializing_if = "Option::is_none")]
        object: Option<ContentDigest>,
    },
    End {
        id: UploadRequestId,
        body_bytes: u64,
        timeline: Vec<(u64, u64)>,
    },
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub(super) enum JournalError {
    #[error2(display("上传计量字节数溢出"))]
    Bytes { backtrace: Backtrace },
    #[error2(display("上传计量时间无法表示为毫秒"))]
    Millis {
        source: TryFromIntError,
        backtrace: Backtrace,
    },
    #[error2(display("上传计量时钟早于 Unix 纪元"))]
    Clock {
        source: SystemTimeError,
        backtrace: Backtrace,
    },
    #[error2(display("上传计量事件编码失败"))]
    Encode {
        source: EncodeError,
        backtrace: Backtrace,
    },
    #[error2(display("上传计量文件锁损坏"))]
    Poisoned { backtrace: Backtrace },
    #[error2(display("上传计量文件操作失败"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
}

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
    pub(super) fn open(path: &Path, private_metrics: bool) -> Result<Self, JournalError> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        Self::from_writer(
            Box::new(options.open(path).context(journal_error::Io2)?),
            private_metrics,
        )
        .attach()
    }

    fn from_writer(
        output: Box<dyn Write + Send>,
        private_metrics: bool,
    ) -> Result<Self, JournalError> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context(journal_error::Clock2)?
            .as_nanos();
        let journal = Self(Arc::new(Inner {
            output: Mutex::new(output),
            prefix: format!("{}-{nonce}", std::process::id()),
            sequence: AtomicU64::new(0),
            private_metrics,
        }));
        // 上传计量日志格式 v1。每次打开都记录起点，空日志也能核对是否完整。
        journal
            .write(UploadEvent::Journal {
                version: JournalVersion,
            })
            .attach()?;
        Ok(journal)
    }

    fn write(&self, event: UploadEvent) -> Result<(), JournalError> {
        let mut line = to_vec(&event).context(journal_error::Encode2)?;
        line.push(b'\n');
        let mut output = self
            .0
            .output
            .lock()
            .map_err(|_| journal_error::Poisoned2.build())?;
        output.write_all(&line).context(journal_error::Io2)?;
        output.flush().context(journal_error::Io2)?;
        Ok(())
    }

    pub(super) fn wrap(
        &self,
        inner: BoxStream<'static, Result<Bytes, TransportError>>,
        identity: Option<ContentDigest>,
    ) -> BoxStream<'static, Result<Bytes, TransportError>> {
        let Ok(sequence) = self
            .0
            .sequence
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        else {
            public_warning!("警告：上传计量序号耗尽，本次请求未计量");
            return inner;
        };
        let id = UploadRequestId::try_from(format!("{}-{}", self.0.prefix, sequence))
            .expect("进程号、时间戳和序号只包含数字和短横线");
        if let Err(error) = self
            .write(UploadEvent::Begin {
                id: id.clone(),
                object: identity,
            })
            .attach()
        {
            private_diagnostic!(
                "无法记录上传开始时间\n{}",
                error.backtrace().error_message()
            );
            public_warning!("警告：无法记录上传开始时间");
            return inner;
        }
        CountingStream {
            inner,
            journal: self.clone(),
            id,
            bytes: 0,
            timeline: Vec::new(),
            finished: false,
        }
        .boxed()
    }

    pub(super) fn bytes(&self, bytes: Bytes) -> BoxStream<'static, Result<Bytes, TransportError>> {
        // 仅构建和统一发布显式启用。完整请求体的身份只允许写入随后加密的计量附件。
        let identity = self
            .0
            .private_metrics
            .then(|| ContentDigest::from_bytes(&bytes));
        // 以 64 KB 切片，避免连接失败时把整块尚未消费的 NAR 误算为已交给 HTTP 客户端。
        let chunks = futures_util::stream::unfold((bytes, 0usize), |(bytes, offset)| async move {
            if offset == bytes.len() {
                return None;
            }
            let end = offset.saturating_add(64 << 10).min(bytes.len());
            Some((Ok(bytes.slice(offset..end)), (bytes, end)))
        });
        self.wrap(chunks.boxed(), identity)
    }
}
struct CountingStream {
    inner: BoxStream<'static, Result<Bytes, TransportError>>,
    journal: UploadJournal,
    id: UploadRequestId,
    bytes: u64,
    timeline: Vec<(u64, u64)>,
    finished: bool,
}
impl CountingStream {
    fn record(&mut self, n: u64) -> Result<(), JournalError> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context(journal_error::Clock2)?;
        let ms = u64::try_from(elapsed.as_millis()).context(journal_error::Millis2)?;
        self.bytes = self.bytes.checked_add(n).context(journal_error::Bytes2)?;
        match self.timeline.last_mut() {
            Some((at, total)) if *at == ms => {
                *total = total.checked_add(n).context(journal_error::Bytes2)?
            }
            _ => self.timeline.push((ms, n)),
        }
        Ok(())
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let event = UploadEvent::End {
            id: self.id.clone(),
            body_bytes: self.bytes,
            timeline: mem::take(&mut self.timeline),
        };
        if let Err(error) = self.journal.write(event).attach() {
            private_diagnostic!("上传计量日志不完整\n{}", error.backtrace().error_message());
            public_warning!("警告：上传计量日志不完整");
        }
    }
}
impl Stream for CountingStream {
    type Item = Result<Bytes, TransportError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                // 同毫秒的分块合并，跨越构建结束时刻的请求只把已消费部分计入构建期间。
                if !self.finished
                    && let Err(error) = self.record(widen(bytes.len())).attach()
                {
                    // 缺失 End 会让报告明确标记不完整，上传流本身继续交付。
                    self.finished = true;
                    private_diagnostic!("上传计量失败\n{}", error.backtrace().error_message());
                    public_warning!("警告：上传计量失败");
                }
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(None) => {
                self.finish();
                Poll::Ready(None)
            }
            other => other,
        }
    }
}
impl Drop for CountingStream {
    fn drop(&mut self) {
        // 强制终止或写入失败会缺少 end；报告端必须显示计量不完整，不能当作零上传。
        self.finish();
    }
}
#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use crate::error::transport_error;
    use bytes::Bytes;
    use error2::prelude::*;
    use futures_util::{StreamExt, stream};
    use nixcache_core::json::from_str;

    use super::{CountingStream, JournalError, UploadEvent, UploadJournal, UploadRequestId};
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
        fn events(&self) -> Vec<UploadEvent> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|line| from_str(line).unwrap())
                .collect()
        }
    }
    #[test]
    fn rejects_invalid_upload_event_inputs() {
        for raw in [
            r#"{"event":"journal","version":2}"#,
            r#"{"event":"journal","version":1,"extra":true}"#,
            r#"{"event":"begin","id":""}"#,
            r#"{"event":"begin","id":"first","id":"second"}"#,
            r#"{"event":"end","id":"bad/id","body_bytes":0,"timeline":[]}"#,
        ] {
            assert!(from_str::<UploadEvent>(raw).is_err());
        }
    }

    #[tokio::test]
    async fn byte_overflow_leaves_measurement_incomplete_and_delivers_body() {
        let output = Output::default();
        let journal = UploadJournal::from_writer(Box::new(output.clone()), false).unwrap();
        let id = UploadRequestId::try_from(String::from("1-2-3")).unwrap();
        journal
            .write(UploadEvent::Begin {
                id: id.clone(),
                object: None,
            })
            .unwrap();
        let mut body = CountingStream {
            inner: stream::iter([Ok(Bytes::from_static(b"x"))]).boxed(),
            journal,
            id,
            bytes: u64::MAX,
            timeline: Vec::new(),
            finished: false,
        };
        assert_eq!(body.next().await.unwrap().unwrap(), "x");
        assert!(body.next().await.is_none());
        drop(body);
        assert!(matches!(
            output.events().as_slice(),
            [UploadEvent::Journal { .. }, UploadEvent::Begin { .. }]
        ));
    }

    #[tokio::test]
    async fn counts_consumed_chunks_and_retries_without_content() {
        let output = Output::default();
        let journal = UploadJournal::from_writer(Box::new(output.clone()), false).unwrap();
        for _ in 0..2 {
            let mut body = journal.bytes(Bytes::from(vec![42; 100_000]));
            assert_eq!(body.next().await.unwrap().unwrap().len(), 65_536);
            drop(body);
        }
        let events = output.events();
        let ends: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                UploadEvent::End {
                    id,
                    body_bytes,
                    timeline,
                } => Some((id, body_bytes, timeline)),
                UploadEvent::Journal { .. } | UploadEvent::Begin { .. } => None,
            })
            .collect();
        assert_eq!(ends.len(), 2);
        assert_eq!(
            ends.iter()
                .map(|item| item.1)
                .copied()
                .try_fold(0u64, u64::checked_add)
                .unwrap(),
            131_072
        );
        assert_ne!(ends[0].0, ends[1].0);
        for (_, _, timeline) in ends {
            assert_eq!(timeline[0].1, 65_536);
            assert!(timeline[0].0 > 0);
        }
    }
    #[tokio::test]
    async fn empty_journal_is_valid_zero_and_stream_counts_only_successful_chunks() {
        let output = Output::default();
        let journal = UploadJournal::from_writer(Box::new(output.clone()), false).unwrap();
        assert_eq!(output.events().len(), 1);
        let stream = futures_util::stream::iter(vec![
            Ok(Bytes::from_static(b"abc")),
            Err(io::Error::from(io::ErrorKind::ConnectionReset).context(transport_error::Io2)),
        ])
        .boxed();
        let mut stream = journal.wrap(stream, None);
        assert!(stream.next().await.unwrap().is_ok());
        assert!(stream.next().await.unwrap().is_err());
        drop(stream);
        assert!(matches!(
            output.events().last(),
            Some(UploadEvent::End { body_bytes: 3, .. })
        ));
    }
    #[tokio::test]
    async fn journal_failure_does_not_break_upload() {
        struct Limited(usize);
        impl Write for Limited {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0 = self.0.checked_sub(1).ok_or(io::ErrorKind::StorageFull)?;
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for limit in [1, 2] {
            let journal = UploadJournal::from_writer(Box::new(Limited(limit)), false).unwrap();
            let mut stream = journal.bytes(Bytes::from_static(b"abc"));
            assert_eq!(stream.next().await.unwrap().unwrap(), "abc");
            assert!(stream.next().await.is_none());
        }
    }

    #[test]
    fn rejects_unwritable_journal_before_upload() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::PermissionDenied.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(
            matches!(UploadJournal::from_writer(Box::new(Broken), false), Err(JournalError::Io { source: error, .. }) if error.kind() == io::ErrorKind::PermissionDenied)
        );
    }
}
