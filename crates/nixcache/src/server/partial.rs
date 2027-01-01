//! 同一用户的临时代理和常驻代理共用配额锁。按归档大小预留，避免并发写入超额。
use crate::server::error::partial_error;
use error2::prelude::*;
use nixcache_core::widen;
use std::{
    ffi::OsString,
    fs::{self, File, TryLockError},
    io::{self, ErrorKind, Write},
    num::NonZeroU64,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use nixcache_ghcr::ContentDigest;
use tempfile::NamedTempFile;

use super::{download::ArchiveHash, error::PartialError};

pub(super) fn private(path: &Path, uid: u32) -> Result<(), PartialError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .context(partial_error::Io2)?;
    let meta = path.symlink_metadata().context(partial_error::Io2)?;
    if !meta.is_dir() {
        return partial_error::NotDirectory2.fail();
    }
    if meta.uid() != uid {
        return partial_error::Owner2 {
            expected: uid,
            actual: meta.uid(),
        }
        .fail();
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).context(partial_error::Io2)?;
    Ok(())
}

#[derive(Clone)]
pub(super) struct Store {
    index: PathBuf,
    root: PathBuf,
    identity: (u64, u64),
    limit: u64,
    ttl: Duration,
}

pub(super) struct Archive {
    index: PathBuf,
    dir: PathBuf,
    _lock: File,
}

fn lock(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn acquired(result: Result<(), TryLockError>) -> Result<bool, PartialError> {
    match result {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(error @ TryLockError::Error(_)) => Err(error.context(partial_error::Lock2)),
    }
}

fn namespace(index: &Path) -> String {
    let digest = ContentDigest::from_bytes(index.as_os_str().as_encoded_bytes());
    format!("nixcache-{}", &digest.as_str()["sha256:".len()..])
}

impl Store {
    pub(super) fn new(
        index: &Path,
        parent: &Path,
        limit: u64,
        ttl: Duration,
    ) -> Result<Self, PartialError> {
        let root = parent.join(namespace(index));
        let uid = index.metadata().context(partial_error::Io2)?.uid();
        private(&root, uid).attach()?;
        // 记录实际位置，换目录或注销时仍能找到此前的残片。
        let root = root.canonicalize().context(partial_error::Io2)?;
        let metadata = root.metadata().context(partial_error::Io2)?;
        let roots = index.join("partial-roots");
        private(&roots, uid).attach()?;
        let guard = lock(&index.join(".quota")).context(partial_error::Io2)?;
        guard.lock().context(partial_error::Io2)?;
        let key = ContentDigest::from_bytes(root.as_os_str().as_encoded_bytes());
        fs::write(
            roots.join(key.as_str()),
            root.as_os_str().as_encoded_bytes(),
        )
        .context(partial_error::Io2)?;
        Ok(Self {
            index: index.to_owned(),
            root,
            identity: (metadata.dev(), metadata.ino()),
            limit,
            ttl,
        })
    }

    pub(super) fn reserve(
        &self,
        hash: &ArchiveHash,
        size: NonZeroU64,
    ) -> Result<Option<Archive>, PartialError> {
        let size = size.get();
        if size > self.limit {
            return Ok(None);
        }
        let guard = lock(&self.index.join(".quota")).context(partial_error::Io2)?;
        guard.lock().context(partial_error::Io2)?;
        // 内存盘可能在两次下载之间卸载。根目录不再是启动时的同一个目录时禁用落盘。
        let metadata = self.root.symlink_metadata().context(partial_error::Io2)?;
        if (metadata.dev(), metadata.ino()) != self.identity {
            return Ok(None);
        }
        let dir = self.root.join(format!("{hash}-{size}"));
        let mut total = u128::from(size);
        let mut active_bytes = 0_u128;
        let mut candidates = Vec::new();
        for root in locations(&self.index).attach()? {
            for entry in fs::read_dir(&root).context(partial_error::Io2)? {
                let entry = entry.context(partial_error::Io2)?;
                if !entry.file_type().context(partial_error::Io2)?.is_dir() {
                    continue;
                }
                let path = entry.path();
                let Some(len) = archive_size(&path) else {
                    continue;
                };
                let modified = entry
                    .metadata()
                    .context(partial_error::Io2)?
                    .modified()
                    .context(partial_error::Io2)?;
                let active = lock(&path.join(".active")).context(partial_error::Io2)?;
                if !acquired(active.try_lock()).attach()? {
                    if path == dir {
                        return Ok(None);
                    }
                    active_bytes = active_bytes
                        .checked_add(u128::from(len))
                        .context(partial_error::Overflow2)?;
                    total = total
                        .checked_add(u128::from(len))
                        .context(partial_error::Overflow2)?;
                } else if modified.elapsed().unwrap_or_default() >= self.ttl
                    || !has_segments(&path).context(partial_error::Io2)?
                {
                    fs::remove_dir_all(path).context(partial_error::Io2)?;
                } else if path != dir {
                    total = total
                        .checked_add(u128::from(len))
                        .context(partial_error::Overflow2)?;
                    candidates.push((modified, path, len));
                }
            }
        }
        if active_bytes > u128::from(self.limit.abs_diff(size)) {
            return Ok(None);
        }
        candidates.sort_by_key(|(modified, _, _)| *modified);
        for (_, path, len) in candidates {
            if total <= u128::from(self.limit) {
                break;
            }
            fs::remove_dir_all(path).context(partial_error::Io2)?;
            total = total
                .checked_sub(u128::from(len))
                .context(partial_error::Overflow2)?;
        }
        if total > u128::from(self.limit) {
            return Ok(None);
        }
        if !dir.try_exists().context(partial_error::Io2)? {
            fs::create_dir(&dir).context(partial_error::Io2)?;
        }
        let active = lock(&dir.join(".active")).context(partial_error::Io2)?;
        active.try_lock().context(partial_error::Lock2)?;
        // 进程非正常退出可能留下未提交的临时分段。再次预留时先回收它们。
        for item in fs::read_dir(&dir).context(partial_error::Io2)? {
            let item = item.context(partial_error::Io2)?;
            if item.file_name().to_string_lossy().starts_with(".tmp") {
                fs::remove_file(item.path()).context(partial_error::Io2)?;
            }
        }
        File::open(&dir)
            .context(partial_error::Io2)?
            .set_modified(SystemTime::now())
            .context(partial_error::Io2)?;
        Ok(Some(Archive {
            index: self.index.clone(),
            dir,
            _lock: active,
        }))
    }
}

fn has_segments(dir: &Path) -> io::Result<bool> {
    for item in fs::read_dir(dir)? {
        if item?.file_name().to_string_lossy().parse::<u64>().is_ok() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `None` 表示目录名未声明可识别的归档与大小，清理时必须跳过。
fn archive_size(path: &Path) -> Option<u64> {
    let (hash, size) = path.file_name()?.to_str()?.split_once('-')?;
    let key = ArchiveHash::from_directory(hash)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "只识别可计入配额的标准归档目录，其他目录不得删除"
    )]
    let bytes = size.parse::<NonZeroU64>().ok()?;
    (format!("{key}-{bytes}") == path.file_name()?.to_str()?).then_some(bytes.get())
}

// 所有配置过的位置共享同一把配额锁，改目录不会得到额外的预算。
fn locations(index: &Path) -> Result<Vec<PathBuf>, PartialError> {
    let roots = index.join("partial-roots");
    let mut result = Vec::new();
    if roots.try_exists().context(partial_error::Io2)? {
        for entry in fs::read_dir(roots).context(partial_error::Io2)? {
            let root = PathBuf::from(OsString::from_vec(
                fs::read(entry.context(partial_error::Io2)?.path()).context(partial_error::Io2)?,
            ));
            if root.try_exists().context(partial_error::Io2)?
                && root.file_name() == Some(namespace(index).as_ref())
            {
                private(&root, index.metadata().context(partial_error::Io2)?.uid()).attach()?;
                result.push(root);
            }
        }
    }
    Ok(result)
}

pub(super) fn clear(index: &Path) -> Result<(usize, usize), PartialError> {
    let mut removed = 0usize;
    let mut busy = 0usize;
    let guard = lock(&index.join(".quota")).context(partial_error::Io2)?;
    guard.lock().context(partial_error::Io2)?;
    for root in locations(index).attach()? {
        for item in fs::read_dir(root).context(partial_error::Io2)? {
            let item = item.context(partial_error::Io2)?;
            let path = item.path();
            if !item.file_type().context(partial_error::Io2)?.is_dir()
                || archive_size(&path).is_none()
            {
                continue;
            }
            let active = lock(&path.join(".active")).context(partial_error::Io2)?;
            if acquired(active.try_lock()).attach()? {
                fs::remove_dir_all(path).context(partial_error::Io2)?;
                removed = removed.checked_add(1).context(partial_error::Overflow2)?;
            } else {
                busy = busy.checked_add(1).context(partial_error::Overflow2)?;
            }
        }
    }
    Ok((removed, busy))
}

impl Archive {
    pub(super) fn contains(&self, start: u64, len: u64) -> bool {
        self.dir
            .join(start.to_string())
            .metadata()
            .is_ok_and(|m| m.len() == len)
    }

    pub(super) fn read(&self, start: u64, len: u64) -> Result<Option<Vec<u8>>, PartialError> {
        let path = self.dir.join(start.to_string());
        let metadata = match path.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.context(partial_error::Io2)),
        };
        if !metadata.is_file() {
            return partial_error::NotFile2.fail();
        }
        if metadata.len() != len {
            return Ok(None);
        }
        let bytes = fs::read(path).context(partial_error::Io2)?;
        Ok((widen(bytes.len()) == len).then_some(bytes))
    }

    pub(super) fn save(&self, start: u64, bytes: &[u8]) -> Result<(), PartialError> {
        let path = self.dir.join(start.to_string());
        if path.try_exists().context(partial_error::Io2)? {
            fs::remove_file(&path).context(partial_error::Io2)?
        }
        let mut tmp = NamedTempFile::new_in(&self.dir).context(partial_error::Io2)?;
        tmp.write_all(bytes).context(partial_error::Io2)?;
        tmp.persist(path).context(partial_error::Persist2)?;
        Ok(())
    }

    pub(super) fn discard(&self) -> io::Result<()> {
        let guard = lock(&self.index.join(".quota"))?;
        guard.lock()?;
        fs::remove_dir_all(&self.dir)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn lock_io_failure_cannot_count_as_busy() {
        assert!(!acquired(Err(TryLockError::WouldBlock)).unwrap());
        let result = acquired(Err(TryLockError::Error(ErrorKind::PermissionDenied.into())));
        assert!(
            matches!(result,Err(PartialError::Lock {source: TryLockError::Error(error),..}) if error.kind() == ErrorKind::PermissionDenied)
        );
    }

    fn hash(digit: &str) -> ArchiveHash {
        ArchiveHash::parse(&format!("sha256:{}", digit.repeat(64))).unwrap()
    }

    #[test]
    fn invalid_or_empty_archives_are_not_reservations() {
        let key = hash("b");
        assert_eq!(archive_size(Path::new(&format!("{key}-1"))), Some(1));
        for text in [
            format!("{key}-0"),
            format!("{key}-01"),
            format!("{}-1", "x".repeat(52)),
        ] {
            assert!(archive_size(Path::new(&text)).is_none());
        }
    }

    #[test]
    fn distinguishes_wrong_owner_from_symlink() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let uid = root.path().metadata().unwrap().uid();
        let wrong = uid ^ 1;
        assert!(
            matches!(private(root.path(), wrong), Err(PartialError::Owner { expected, actual, .. }) if expected == wrong && actual == uid)
        );
        let link = root.path().join("link");
        symlink(root.path(), &link).unwrap();
        assert!(matches!(
            private(&link, uid),
            Err(PartialError::NotDirectory { .. })
        ));
    }

    #[test]
    fn resume_quota_and_clear_skip_active() {
        let index = tempdir().unwrap();
        let parent = tempdir().unwrap();
        let store = Store::new(index.path(), parent.path(), 10, Duration::from_secs(60)).unwrap();
        let a = hash("a");
        let b = hash("b");
        let first = store
            .reserve(&a, NonZeroU64::new(6).unwrap())
            .unwrap()
            .unwrap();
        assert!(first.read(0, 3).unwrap().is_none());
        let blocked = first.dir.join("0");
        fs::create_dir(&blocked).unwrap();
        let read = first.read(0, 3).unwrap_err();
        let write = first.save(0, b"abc").unwrap_err();
        for failure in [read, write] {
            assert!(
                failure
                    .backtrace()
                    .error_message()
                    .contains("src/server/partial.rs:")
            );
        }
        fs::remove_dir(&blocked).unwrap();
        first.save(0, b"abc").unwrap();
        assert!(
            store
                .reserve(&b, NonZeroU64::new(5).unwrap())
                .unwrap()
                .is_none()
        );
        let other = Store::new(index.path(), index.path(), 10, Duration::from_secs(60)).unwrap();
        assert!(
            other
                .reserve(&b, NonZeroU64::new(5).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .reserve(&a, NonZeroU64::new(6).unwrap())
                .unwrap()
                .is_none()
        );
        assert_eq!(clear(index.path()).unwrap(), (0, 1));
        drop(first);
        let second = store
            .reserve(&a, NonZeroU64::new(6).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(second.read(0, 3).unwrap().unwrap(), b"abc");
        assert!(second.read(0, 4).unwrap().is_none());
        drop(second);
        assert!(
            store
                .reserve(&b, NonZeroU64::new(11).unwrap())
                .unwrap()
                .is_none()
        );
        let next = store
            .reserve(&b, NonZeroU64::new(5).unwrap())
            .unwrap()
            .unwrap();
        assert!(!store.root.join(format!("{a}-6")).exists());
        drop(next);
        assert_eq!(clear(index.path()).unwrap(), (1, 0));
    }

    #[test]
    fn impossible_reservation_preserves_idle_downloads_and_lost_mount_is_not_recreated() {
        let index = tempdir().unwrap();
        let store = Store::new(index.path(), index.path(), 10, Duration::from_secs(60)).unwrap();
        let active = store
            .reserve(&hash("a"), NonZeroU64::new(8).unwrap())
            .unwrap()
            .unwrap();
        let idle = hash("b");
        store
            .reserve(&idle, NonZeroU64::new(1).unwrap())
            .unwrap()
            .unwrap()
            .save(0, b"x")
            .unwrap();
        assert!(
            store
                .reserve(&hash("c"), NonZeroU64::new(4).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(store.root.join(format!("{idle}-1/0")).exists());
        drop(active);
        fs::rename(&store.root, index.path().join("old")).unwrap();
        assert!(store.reserve(&idle, NonZeroU64::new(1).unwrap()).is_err());
        assert!(!store.root.exists());
        fs::create_dir(&store.root).unwrap();
        assert!(
            store
                .reserve(&idle, NonZeroU64::new(1).unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn stale_segments_are_removed() {
        let index = tempdir().unwrap();
        let store = Store::new(index.path(), index.path(), 10, Duration::ZERO).unwrap();
        let key = hash("a");
        store
            .reserve(&key, NonZeroU64::new(6).unwrap())
            .unwrap()
            .unwrap()
            .save(0, b"abc")
            .unwrap();
        let next = store
            .reserve(&key, NonZeroU64::new(6).unwrap())
            .unwrap()
            .unwrap();
        assert!(next.read(0, 3).unwrap().is_none());
        next.discard().unwrap();
        assert_eq!(clear(index.path()).unwrap(), (0, 0));
    }
}
