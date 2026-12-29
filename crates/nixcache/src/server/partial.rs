//! 同一用户的临时代理和常驻代理共用配额锁。按归档大小预留，避免并发写入超额。
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Write},
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use nixcache_ghcr::ContentDigest;
use tempfile::NamedTempFile;

use super::error::PartialError;

pub(super) fn private(path: &Path, uid: u32) -> Result<(), PartialError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() {
        return Err(PartialError::NotDirectory);
    }
    if meta.uid() != uid {
        return Err(PartialError::Owner {
            expected: uid,
            actual: meta.uid(),
        });
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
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
        let uid = index.metadata()?.uid();
        private(&root, uid)?;
        // 记录实际位置，换目录或注销时仍能找到此前的残片。
        let root = root.canonicalize()?;
        let metadata = root.metadata()?;
        let roots = index.join("partial-roots");
        private(&roots, uid)?;
        let guard = lock(&index.join(".quota"))?;
        guard.lock()?;
        let key = ContentDigest::from_bytes(root.as_os_str().as_encoded_bytes());
        fs::write(
            roots.join(key.as_str()),
            root.as_os_str().as_encoded_bytes(),
        )?;
        Ok(Self {
            index: index.to_owned(),
            root,
            identity: (metadata.dev(), metadata.ino()),
            limit,
            ttl,
        })
    }

    pub(super) fn reserve(&self, hash: &str, size: u64) -> Result<Option<Archive>, PartialError> {
        if size > self.limit {
            return Ok(None);
        }
        let guard = lock(&self.index.join(".quota"))?;
        guard.lock()?;
        // 内存盘可能在两次下载之间卸载。根目录不再是启动时的同一个目录时禁用落盘。
        let metadata = self.root.symlink_metadata()?;
        if (metadata.dev(), metadata.ino()) != self.identity {
            return Ok(None);
        }
        let dir = self.root.join(format!("{hash}-{size}"));
        let mut total = size;
        let mut active_bytes = 0_u64;
        let mut candidates = Vec::new();
        for root in locations(&self.index)? {
            for entry in fs::read_dir(&root)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let path = entry.path();
                let Some(len) = archive_size(&path) else {
                    continue;
                };
                let modified = entry.metadata()?.modified()?;
                let active = lock(&path.join(".active"))?;
                if active.try_lock().is_err() {
                    if path == dir {
                        return Ok(None);
                    }
                    active_bytes = active_bytes.saturating_add(len);
                    total = total.saturating_add(len);
                } else if modified.elapsed().unwrap_or_default() >= self.ttl
                    || !has_segments(&path)?
                {
                    fs::remove_dir_all(path)?;
                } else if path != dir {
                    total = total.saturating_add(len);
                    candidates.push((modified, path, len));
                }
            }
        }
        if active_bytes > self.limit - size {
            return Ok(None);
        }
        candidates.sort_by_key(|(modified, _, _)| *modified);
        for (_, path, len) in candidates {
            if total <= self.limit {
                break;
            }
            fs::remove_dir_all(path)?;
            total -= len;
        }
        if total > self.limit {
            return Ok(None);
        }
        if !dir.try_exists()? {
            fs::create_dir(&dir)?;
        }
        let active = lock(&dir.join(".active"))?;
        active.try_lock()?;
        // 进程非正常退出可能留下未提交的临时分段。再次预留时先回收它们。
        for item in fs::read_dir(&dir)? {
            let item = item?;
            if item.file_name().to_string_lossy().starts_with(".tmp") {
                fs::remove_file(item.path())?;
            }
        }
        File::open(&dir)?.set_modified(SystemTime::now())?;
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

fn archive_size(path: &Path) -> Option<u64> {
    let (hash, size) = path.file_name()?.to_str()?.split_once('-')?;
    // SHA-256 的 Nix base32 表示固定长 52 字符。
    (hash.len() == 52 && hash.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| size.parse().ok())?
}

// 所有配置过的位置共享同一把配额锁，改目录不会得到额外的预算。
fn locations(index: &Path) -> Result<Vec<PathBuf>, PartialError> {
    let roots = index.join("partial-roots");
    let mut result = Vec::new();
    if roots.try_exists()? {
        for entry in fs::read_dir(roots)? {
            let root = PathBuf::from(OsString::from_vec(fs::read(entry?.path())?));
            if root.try_exists()? && root.file_name() == Some(namespace(index).as_ref()) {
                private(&root, index.metadata()?.uid())?;
                result.push(root);
            }
        }
    }
    Ok(result)
}

pub(super) fn clear(index: &Path) -> Result<(usize, usize), PartialError> {
    let mut removed = 0;
    let mut busy = 0;
    let guard = lock(&index.join(".quota"))?;
    guard.lock()?;
    for root in locations(index)? {
        for item in fs::read_dir(root)? {
            let item = item?;
            let path = item.path();
            if !item.file_type()?.is_dir() || archive_size(&path).is_none() {
                continue;
            }
            let active = lock(&path.join(".active"))?;
            if active.try_lock().is_ok() {
                fs::remove_dir_all(path)?;
                removed += 1;
            } else {
                busy += 1;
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

    pub(super) fn read(&self, start: u64, len: u64) -> Option<Vec<u8>> {
        let path = self.dir.join(start.to_string());
        if path.metadata().ok()?.len() != len {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        (bytes.len() as u64 == len).then_some(bytes)
    }

    pub(super) fn save(&self, start: u64, bytes: &[u8]) -> io::Result<()> {
        let path = self.dir.join(start.to_string());
        if path.try_exists()? {
            fs::remove_file(&path)?
        }
        let mut tmp = NamedTempFile::new_in(&self.dir)?;
        tmp.write_all(bytes)?;
        tmp.persist(path)?;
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
    fn distinguishes_wrong_owner_from_symlink() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let uid = root.path().metadata().unwrap().uid();
        let wrong = uid.wrapping_add(1);
        assert!(matches!(private(root.path(), wrong),
            Err(PartialError::Owner { expected, actual }) if expected == wrong && actual == uid));
        let link = root.path().join("link");
        symlink(root.path(), &link).unwrap();
        assert!(matches!(
            private(&link, uid),
            Err(PartialError::NotDirectory)
        ));
    }

    #[test]
    fn resume_quota_and_clear_skip_active() {
        let index = tempdir().unwrap();
        let parent = tempdir().unwrap();
        let store = Store::new(index.path(), parent.path(), 10, Duration::from_secs(60)).unwrap();
        let a = "a".repeat(52);
        let b = "b".repeat(52);
        let first = store.reserve(&a, 6).unwrap().unwrap();
        first.save(0, b"abc").unwrap();
        assert!(store.reserve(&b, 5).unwrap().is_none());
        let other = Store::new(index.path(), index.path(), 10, Duration::from_secs(60)).unwrap();
        assert!(other.reserve(&b, 5).unwrap().is_none());
        assert!(store.reserve(&a, 6).unwrap().is_none());
        assert_eq!(clear(index.path()).unwrap(), (0, 1));
        drop(first);
        let second = store.reserve(&a, 6).unwrap().unwrap();
        assert_eq!(second.read(0, 3).unwrap(), b"abc");
        assert!(second.read(0, 4).is_none());
        drop(second);
        assert!(store.reserve(&b, 11).unwrap().is_none());
        let next = store.reserve(&b, 5).unwrap().unwrap();
        assert!(!store.root.join(format!("{a}-6")).exists());
        drop(next);
        assert_eq!(clear(index.path()).unwrap(), (1, 0));
    }

    #[test]
    fn impossible_reservation_preserves_idle_downloads_and_lost_mount_is_not_recreated() {
        let index = tempdir().unwrap();
        let store = Store::new(index.path(), index.path(), 10, Duration::from_secs(60)).unwrap();
        let active = store.reserve(&"a".repeat(52), 8).unwrap().unwrap();
        let idle = "b".repeat(52);
        store
            .reserve(&idle, 1)
            .unwrap()
            .unwrap()
            .save(0, b"x")
            .unwrap();
        assert!(store.reserve(&"c".repeat(52), 4).unwrap().is_none());
        assert!(store.root.join(format!("{idle}-1/0")).exists());
        drop(active);
        fs::rename(&store.root, index.path().join("old")).unwrap();
        assert!(store.reserve(&idle, 1).is_err());
        assert!(!store.root.exists());
        fs::create_dir(&store.root).unwrap();
        assert!(store.reserve(&idle, 1).unwrap().is_none());
    }

    #[test]
    fn stale_segments_are_removed() {
        let index = tempdir().unwrap();
        let store = Store::new(index.path(), index.path(), 10, Duration::ZERO).unwrap();
        let key = "a".repeat(52);
        store
            .reserve(&key, 6)
            .unwrap()
            .unwrap()
            .save(0, b"abc")
            .unwrap();
        let next = store.reserve(&key, 6).unwrap().unwrap();
        assert!(next.read(0, 3).is_none());
        next.discard().unwrap();
        assert_eq!(clear(index.path()).unwrap(), (0, 0));
    }
}
