// 仅保存按内容摘要校验过的元数据原始表示；目录可复制为 artifact，丢失或损坏均回源。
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
use thiserror::Error;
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

#[derive(Debug, Error)]
enum CacheError {
    #[error("缓存长度在当前平台无法表示")]
    Length(#[from] TryFromIntError),
    #[error("缓存临时文件序号溢出")]
    Sequence,
    #[error("缓存读取上限溢出")]
    Limit,
    #[error("元数据缓存对象不是普通文件")]
    NotFile,
    #[error("元数据缓存对象过大，上限 {limit} 字节，实际 {actual} 字节")]
    TooLarge { limit: u64, actual: u64 },
    #[error("元数据缓存对象大小不符，预期 {expected} 字节，实际 {actual} 字节")]
    Size { expected: u64, actual: u64 },
    #[error("读出的元数据缓存摘要不符，预期 {expected}，实际 {actual}")]
    ReadDigest {
        expected: ContentDigest,
        actual: ContentDigest,
    },
    #[error("待写入的元数据缓存摘要不符，预期 {expected}，实际 {actual}")]
    WriteDigest {
        expected: ContentDigest,
        actual: ContentDigest,
    },
    #[error("元数据缓存路径没有父目录")]
    NoParent,
    #[error("缓存写入失败且无法清理临时文件，写入错误 {write}，清理错误 {cleanup}")]
    Cleanup {
        #[source]
        write: io::Error,
        cleanup: io::Error,
    },
    #[error(transparent)]
    Io(#[from] io::Error),
}

fn check_size(actual: u64, size: Option<u64>, limit: u64) -> Result<(), CacheError> {
    if actual > limit {
        return Err(CacheError::TooLarge { limit, actual });
    }
    if let Some(expected) = size
        && actual != expected
    {
        return Err(CacheError::Size { expected, actual });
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
            Err(error) => return Err(error.into()),
        };
        let limit = limit.min(CACHE_OBJECT_LIMIT);
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return Err(CacheError::NotFile);
        }
        check_size(metadata.len(), size, limit)?;
        let mut bytes = Vec::with_capacity(usize::try_from(metadata.len())?);
        file.take(limit.checked_add(1).ok_or(CacheError::Limit)?)
            .read_to_end(&mut bytes)
            .await?;
        check_size(widen(bytes.len()), size, limit)?;
        let actual = ContentDigest::from_bytes(&bytes);
        if actual != *digest {
            return Err(CacheError::ReadDigest {
                expected: digest.clone(),
                actual,
            });
        }
        Ok(Some(Bytes::from(bytes)))
    }

    pub(super) async fn read(
        &self,
        key: &str,
        digest: &ContentDigest,
        size: Option<u64>,
        limit: u64,
    ) -> Option<Bytes> {
        match self.read_checked(key, digest, size, limit).await {
            Ok(Some(bytes)) => {
                progress(&self.counts.hits, 1);
                Some(bytes)
            }
            outcome => {
                progress(&self.counts.misses, 1);
                if outcome.is_err() {
                    progress(&self.counts.invalid, 1);
                }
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
            return Err(CacheError::WriteDigest {
                expected: digest.clone(),
                actual,
            });
        }
        let parent = path.parent().ok_or(CacheError::NoParent)?;
        fs::create_dir_all(parent).await?;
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
                    .map_err(|_| CacheError::Sequence)?
            ));
            match options.open(&temporary).await {
                Ok(file) => break (temporary, file),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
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
                Ok(()) => Err(CacheError::Io(write)),
                Err(cleanup) => Err(CacheError::Cleanup { write, cleanup }),
            };
        }
        Ok(())
    }

    pub(super) async fn write(&self, key: &str, digest: &ContentDigest, bytes: Bytes) {
        if widen(bytes.len()) > CACHE_OBJECT_LIMIT {
            return;
        }
        if self.write_checked(key, digest, &bytes).await.is_ok() {
            progress(&self.counts.stored, 1);
        } else {
            progress(&self.counts.write_errors, 1);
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
                actual: 3
            })
        ));
        assert!(matches!(
            cache.read_checked("key", &digest, None, 2).await,
            Err(CacheError::TooLarge {
                limit: 2,
                actual: 3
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
