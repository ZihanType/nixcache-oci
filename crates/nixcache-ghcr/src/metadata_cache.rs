// 仅保存按内容摘要校验过的元数据原始表示；目录可复制为 artifact，丢失或损坏均回源。
use error2::prelude::*;
use nixcache_core::diagnostic;
use nixcache_core::widen;
use std::num::TryFromIntError;
use std::{
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use crate::{ContentDigest, MetadataCacheStats};
use bytes::Bytes;
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncReadExt, AsyncWriteExt},
};

// 单个缓存对象最多 64 MiB，与索引元数据有界读取一致；不会缓存 NAR 数据流。
const CACHE_OBJECT_LIMIT: u64 = 64 << 20;

#[derive(Debug, Clone, Copy)]
pub(super) enum RequestKind {
    Get,
    Head,
    Write,
    Delete,
}

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
enum CacheError {
    #[error2(display("缓存长度在当前平台无法表示"))]
    Length {
        source: TryFromIntError,
        backtrace: Backtrace,
    },
    #[error2(display("缓存临时文件序号溢出"))]
    Sequence { backtrace: Backtrace },
    #[error2(display("缓存读取上限溢出"))]
    Limit { backtrace: Backtrace },
    #[error2(display("元数据缓存对象不是普通文件"))]
    NotFile { backtrace: Backtrace },
    #[error2(display("元数据缓存对象过大，上限 {limit} 字节，实际 {actual} 字节"))]
    TooLarge {
        limit: u64,
        actual: u64,
        backtrace: Backtrace,
    },
    #[error2(display("元数据缓存对象大小不符，预期 {expected} 字节，实际 {actual} 字节"))]
    Size {
        expected: u64,
        actual: u64,
        backtrace: Backtrace,
    },
    #[error2(display("读出的元数据缓存摘要不符，预期 {expected}，实际 {actual}"))]
    ReadDigest {
        expected: ContentDigest,
        actual: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("待写入的元数据缓存摘要不符，预期 {expected}，实际 {actual}"))]
    WriteDigest {
        expected: ContentDigest,
        actual: ContentDigest,
        backtrace: Backtrace,
    },
    #[error2(display("元数据缓存路径没有父目录"))]
    NoParent { backtrace: Backtrace },
    #[error2(display("缓存写入失败且无法清理临时文件，写入错误 {source}，清理错误 {cleanup}"))]
    Cleanup {
        source: io::Error,
        cleanup: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("{source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
}

fn check_size(actual: u64, size: Option<u64>, limit: u64) -> Result<(), CacheError> {
    if actual > limit {
        return cache_error::TooLarge2 { limit, actual }.fail();
    }
    if let Some(expected) = size
        && actual != expected
    {
        return cache_error::Size2 { expected, actual }.fail();
    }
    Ok(())
}

// 请求与等待计数只供进度展示，到达上限后保持单调。
fn progress(counter: &AtomicU64, delta: u64) {
    counter.update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        n.saturating_add(delta)
    });
}

#[derive(Debug, Default)]
struct Counters {
    hits: AtomicU64,
    misses: AtomicU64,
    invalid: AtomicU64,
    stored: AtomicU64,
    write_errors: AtomicU64,
    get_requests: AtomicU64,
    head_requests: AtomicU64,
    write_requests: AtomicU64,
    delete_requests: AtomicU64,
    retries: AtomicU64,
    retry_wait_millis: AtomicU64,
    requested_wait_millis: AtomicU64,
}

#[derive(Debug)]
pub(super) struct MetadataDiskCache {
    root: PathBuf,
    counts: Counters,
    next_temp: AtomicU64,
}

impl MetadataDiskCache {
    pub(super) fn new(path: &Path) -> Self {
        Self {
            root: path.join("v1"),
            counts: Counters::default(),
            next_temp: AtomicU64::new(0),
        }
    }

    fn entry_path(&self, key: &str, digest: &ContentDigest) -> PathBuf {
        let namespace = ContentDigest::from_bytes(key.as_bytes());
        let hash = &namespace.as_str()[7..];
        self.root
            .join(&hash[..2])
            .join(format!("{hash}-{}", &digest.as_str()[7..]))
    }

    async fn read_checked(
        &self,
        key: &str,
        digest: &ContentDigest,
        size: Option<u64>,
        limit: u64,
    ) -> Result<Option<Bytes>, CacheError> {
        let path = self.entry_path(key, digest);
        let file = match File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.context(cache_error::Io2)),
        };
        let limit = limit.min(CACHE_OBJECT_LIMIT);
        let metadata = file.metadata().await.context(cache_error::Io2)?;
        if !metadata.is_file() {
            return cache_error::NotFile2.fail();
        }
        check_size(metadata.len(), size, limit).attach()?;
        let mut bytes =
            Vec::with_capacity(usize::try_from(metadata.len()).context(cache_error::Length2)?);
        file.take(limit.checked_add(1).context(cache_error::Limit2)?)
            .read_to_end(&mut bytes)
            .await
            .context(cache_error::Io2)?;
        check_size(widen(bytes.len()), size, limit).attach()?;
        let actual = ContentDigest::from_bytes(&bytes);
        if actual != *digest {
            return cache_error::ReadDigest2 {
                expected: digest.clone(),
                actual,
            }
            .fail();
        }
        Ok(Some(Bytes::from(bytes)))
    }

    /// `None` 表示本地没有可复用的元数据，读取异常已单独记录，调用方改查远端。
    pub(super) async fn read(
        &self,
        key: &str,
        digest: &ContentDigest,
        size: Option<u64>,
        limit: u64,
    ) -> Option<Bytes> {
        match self.read_checked(key, digest, size, limit).await.attach() {
            Ok(Some(bytes)) => {
                progress(&self.counts.hits, 1);
                Some(bytes)
            }
            Ok(None) => {
                progress(&self.counts.misses, 1);
                None
            }
            Err(error) => {
                progress(&self.counts.misses, 1);
                progress(&self.counts.invalid, 1);
                diagnostic!(
                    "元数据缓存读取失败，重新请求远端\n{}",
                    error.backtrace().error_message()
                );
                None
            }
        }
    }

    async fn write_checked(
        &self,
        key: &str,
        digest: &ContentDigest,
        bytes: &[u8],
    ) -> Result<(), CacheError> {
        let path = self.entry_path(key, digest);
        let actual = ContentDigest::from_bytes(bytes);
        if actual != *digest {
            return cache_error::WriteDigest2 {
                expected: digest.clone(),
                actual,
            }
            .fail();
        }
        let parent = path.parent().context(cache_error::NoParent2)?;
        fs::create_dir_all(parent).await.context(cache_error::Io2)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        // 同一目录可供多个客户端并发预热，各自只改名和清理独占创建的临时文件。
        let (temporary, mut file) = loop {
            let temporary = path.with_extension(format!(
                "tmp-{}-{}",
                process::id(),
                self.next_temp
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                    .map_err(|_| cache_error::Sequence2.build())?
            ));
            match options.open(&temporary).await {
                Ok(file) => break (temporary, file),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.context(cache_error::Io2)),
            }
        };
        let result = async {
            file.write_all(bytes).await?;
            file.flush().await?;
            drop(file);
            fs::rename(&temporary, &path).await
        }
        .await;
        if let Err(write) = result {
            return match fs::remove_file(&temporary).await {
                Ok(()) => Err(write.context(cache_error::Io2)),
                Err(cleanup) => Err(write.context(cache_error::Cleanup2 { cleanup })),
            };
        }
        Ok(())
    }

    pub(super) async fn write(&self, key: &str, digest: &ContentDigest, bytes: Bytes) {
        if widen(bytes.len()) > CACHE_OBJECT_LIMIT {
            return;
        }
        match self.write_checked(key, digest, &bytes).await.attach() {
            Ok(()) => progress(&self.counts.stored, 1),
            Err(error) => {
                progress(&self.counts.write_errors, 1);
                diagnostic!(
                    "元数据缓存写入失败，继续使用远端结果\n{}",
                    error.backtrace().error_message()
                );
            }
        }
    }

    pub(super) fn request(&self, kind: RequestKind) {
        let count = match kind {
            RequestKind::Get => &self.counts.get_requests,
            RequestKind::Head => &self.counts.head_requests,
            RequestKind::Write => &self.counts.write_requests,
            RequestKind::Delete => &self.counts.delete_requests,
        };
        progress(count, 1);
    }

    pub(super) fn wait(&self, delay: Duration) -> Result<(), TryFromIntError> {
        progress(
            &self.counts.requested_wait_millis,
            u64::try_from(delay.as_millis())?,
        );
        Ok(())
    }

    pub(super) fn retry(&self, delay: Duration) -> Result<(), TryFromIntError> {
        progress(&self.counts.retries, 1);
        let ms = u64::try_from(delay.as_millis())?;
        progress(&self.counts.requested_wait_millis, ms);
        progress(&self.counts.retry_wait_millis, ms);
        Ok(())
    }

    pub(super) fn stats(&self) -> MetadataCacheStats {
        MetadataCacheStats {
            hits: self.counts.hits.load(Ordering::Relaxed),
            misses: self.counts.misses.load(Ordering::Relaxed),
            invalid: self.counts.invalid.load(Ordering::Relaxed),
            stored: self.counts.stored.load(Ordering::Relaxed),
            write_errors: self.counts.write_errors.load(Ordering::Relaxed),
            get_requests: self.counts.get_requests.load(Ordering::Relaxed),
            head_requests: self.counts.head_requests.load(Ordering::Relaxed),
            write_requests: self.counts.write_requests.load(Ordering::Relaxed),
            delete_requests: self.counts.delete_requests.load(Ordering::Relaxed),
            retries: self.counts.retries.load(Ordering::Relaxed),
            retry_wait_millis: self.counts.retry_wait_millis.load(Ordering::Relaxed),
            requested_wait_millis: self.counts.requested_wait_millis.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn progress_saturates_but_unrepresentable_wait_is_not_counted() {
        let dir = tempdir().unwrap();
        let cache = MetadataDiskCache::new(dir.path());
        cache.retry(Duration::from_millis(1)).unwrap();
        assert!(cache.wait(Duration::MAX).is_err());
        assert!(cache.retry(Duration::MAX).is_err());
        let stats = cache.stats();
        assert_eq!(stats.requested_wait_millis, 1);
        assert_eq!(stats.retry_wait_millis, 1);
        assert_eq!(stats.retries, 2);
        cache.wait(Duration::from_millis(u64::MAX)).unwrap();
        assert_eq!(cache.stats().requested_wait_millis, u64::MAX);
    }

    #[tokio::test]
    async fn only_faults_count_as_invalid_or_failed_writes() {
        let dir = tempdir().unwrap();
        let cache = MetadataDiskCache::new(dir.path());
        let digest = ContentDigest::from_bytes(b"abc");
        assert!(cache.read("key", &digest, None, 8).await.is_none());
        assert_eq!(cache.stats().invalid, 0);
        cache
            .write("key", &digest, Bytes::from_static(b"bad"))
            .await;
        assert_eq!(cache.stats().write_errors, 1);
        cache
            .write("key", &digest, Bytes::from_static(b"abc"))
            .await;
        assert!(cache.read("key", &digest, Some(4), 8).await.is_none());
        let stats = cache.stats();
        assert_eq!((stats.stored, stats.misses, stats.invalid), (1, 2, 1));
    }

    #[tokio::test]
    async fn cache_validation_preserves_the_failed_check() {
        let dir = tempdir().unwrap();
        let cache = MetadataDiskCache::new(dir.path());
        let digest = ContentDigest::from_bytes(b"abc");
        assert!(ContentDigest::parse("").is_err());
        assert!(matches!(
            cache.write_checked("key", &digest, b"bad").await,
            Err(CacheError::WriteDigest { .. })
        ));
        cache.write_checked("key", &digest, b"abc").await.unwrap();
        assert!(matches!(
            cache.read_checked("key", &digest, Some(4), 8).await,
            Err(CacheError::Size {
                expected: 4,
                actual: 3,
                ..
            })
        ));
        assert!(matches!(
            cache.read_checked("key", &digest, None, 2).await,
            Err(CacheError::TooLarge {
                limit: 2,
                actual: 3,
                ..
            })
        ));
        fs::write(cache.entry_path("key", &digest), b"bad")
            .await
            .unwrap();
        assert!(matches!(
            cache.read_checked("key", &digest, None, 8).await,
            Err(CacheError::ReadDigest { .. })
        ));
    }
}
