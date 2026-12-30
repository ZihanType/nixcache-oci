//! 在已打开的目录下逐级操作，禁止链接重定向和覆盖。明文同步完成后才发布文件名。
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf, absolute},
};

use error2::prelude::*;
use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, linkat, mkdirat, openat, statat, unlinkat},
    io::Errno,
};
use zeroize::Zeroizing;

use super::{
    ArtifactError, Key, Result, artifact_error, open, random, required_key, write_and_sync,
};

fn child(dir: &File, name: &OsStr) -> rustix::io::Result<File> {
    openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map(File::from)
}

/// 保留已存在的最深一级目录。拿到密钥前不创建输出目录。
struct Root {
    dir: File,
    missing: PathBuf,
}

impl Root {
    fn locate(path: &Path) -> Result<Self> {
        let mut dir = File::open("/").context(artifact_error::Io2)?;
        let mut missing = PathBuf::new();
        let path = absolute(path).context(artifact_error::Io2)?;
        for part in path.components() {
            match part {
                Component::RootDir | Component::CurDir => continue,
                Component::Normal(_) | Component::ParentDir if missing.as_os_str().is_empty() => {
                    match child(&dir, part.as_os_str()) {
                        Ok(next) => dir = next,
                        Err(Errno::NOENT) => missing.push(part),
                        Err(error) => return Err(error.context(artifact_error::Directory2)),
                    }
                }
                Component::Normal(name) => missing.push(name),
                Component::ParentDir | Component::Prefix(_) => {
                    return artifact_error::InvalidPath2.fail();
                }
            }
        }
        Ok(Self { dir, missing })
    }
}

fn identity(dir: &File) -> Result<(u64, u64)> {
    let stat = dir.metadata().context(artifact_error::Io2)?;
    Ok((stat.dev(), stat.ino()))
}

// 按设备和 inode 比较，覆盖大小写不敏感的卷和带 .. 的路径别名。
fn contains(parent: &File, dir: &File) -> Result<bool> {
    let target = identity(parent).attach()?;
    let mut current = dir.try_clone().context(artifact_error::Io2)?;
    loop {
        let id = identity(&current).attach()?;
        if id == target {
            return Ok(true);
        }
        let next = child(&current, OsStr::new("..")).context(artifact_error::Directory2)?;
        if identity(&next).attach()? == id {
            return Ok(false);
        }
        current = next;
    }
}

fn descend(root: &File, relative: &Path, create: bool) -> Result<File> {
    let mut dir = root.try_clone().context(artifact_error::Io2)?;
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return artifact_error::InvalidPath2.fail();
        };
        if create {
            match mkdirat(&dir, name, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.context(artifact_error::Directory2)),
            }
        }
        dir = child(&dir, name).context(artifact_error::Directory2)?;
    }
    Ok(dir)
}

struct Entry {
    input: PathBuf,
    output: PathBuf,
}

#[derive(Default)]
struct Batch {
    entries: Vec<Entry>,
    pending: Vec<PathBuf>,
    failures: Vec<ArtifactError>,
}

impl Batch {
    fn classify(&mut self, dir: &File, relative: &Path, name: &OsStr) -> Result<()> {
        let stat =
            statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).context(artifact_error::Directory2)?;
        let kind = FileType::from_raw_mode(stat.st_mode);
        if kind == FileType::Directory {
            self.pending.push(relative.join(name));
        } else if kind == FileType::RegularFile
            && let Some(stem) = name.as_bytes().strip_suffix(b".enc")
        {
            if matches!(stem, b"" | b"." | b"..") {
                return artifact_error::InvalidPath2.fail();
            }
            self.entries.push(Entry {
                input: relative.join(name),
                output: relative.join(OsStr::from_bytes(stem)),
            });
        }
        Ok(())
    }

    fn scan(&mut self, root: &File, relative: &Path) -> Result<()> {
        let dir = descend(root, relative, false).attach()?;
        for item in Dir::read_from(&dir).context(artifact_error::Directory2)? {
            let entry = item.context(artifact_error::Directory2)?;
            let bytes = entry.file_name().to_bytes();
            if matches!(bytes, b"." | b"..") {
                continue;
            }
            let name = OsStr::from_bytes(bytes);
            if let Err(error) = self.classify(&dir, relative, name).attach() {
                self.failures.push(error.context(artifact_error::Entry2 {
                    path: relative.join(name),
                }));
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<()> {
        if self.failures.is_empty() {
            Ok(())
        } else {
            artifact_error::Batch2 {
                failures: self.failures,
            }
            .fail()
        }
    }
}

fn publish(
    dir: &File,
    name: &OsStr,
    bytes: &[u8],
    sync: impl FnOnce(&File) -> io::Result<()>,
) -> Result<()> {
    let temp = format!(".nixcache-{:032x}", u128::from_ne_bytes(random().attach()?));
    let file = File::from(
        openat(
            dir,
            &temp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .context(artifact_error::Directory2)?,
    );
    let result = write_and_sync(file, bytes, sync).attach().and_then(|()| {
        linkat(dir, &temp, dir, name, AtFlags::empty()).context(artifact_error::Directory2)
    });
    let cleanup = unlinkat(dir, &temp, AtFlags::empty()).context(artifact_error::Directory2);
    match (result, cleanup) {
        (Err(first), Err(second)) => artifact_error::Batch2 {
            failures: vec![first, second],
        }
        .fail(),
        (result, Ok(())) | (Ok(()), result) => result,
    }
}

fn process(input: &File, output: &File, entry: &Entry, key: &Key) -> Result<()> {
    let relative = entry.input.parent().context(artifact_error::InvalidPath2)?;
    let dir = descend(input, relative, false).attach()?;
    let name = entry
        .input
        .file_name()
        .context(artifact_error::InvalidPath2)?;
    let mut file = File::from(
        openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .context(artifact_error::Directory2)?,
    );
    if !file.metadata().context(artifact_error::Io2)?.is_file() {
        return artifact_error::InvalidPath2.fail();
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.read_to_end(&mut bytes).context(artifact_error::Io2)?;
    let body = open(key, None, &mut bytes).attach()?;
    let dir = descend(output, relative, true).attach()?;
    let name = entry
        .output
        .file_name()
        .context(artifact_error::InvalidPath2)?;
    publish(&dir, name, body, File::sync_all).attach()
}

pub(super) fn decrypt(input: &Path, output: &Path, key_file: Option<&Path>) -> Result<()> {
    let source = Root::locate(input).attach()?;
    let input = descend(&source.dir, &source.missing, false).attach()?;
    let target = Root::locate(output).attach()?;
    if contains(&input, &target.dir).attach()?
        || (target.missing.as_os_str().is_empty() && contains(&target.dir, &input).attach()?)
    {
        return artifact_error::Overlap2.fail();
    }
    let mut batch = Batch::default();
    batch.pending.push(PathBuf::new());
    while let Some(path) = batch.pending.pop() {
        if let Err(error) = batch.scan(&input, &path).attach() {
            batch
                .failures
                .push(error.context(artifact_error::Entry2 { path }));
        }
    }
    if batch.entries.is_empty() {
        batch.failures.push(artifact_error::EmptyBatch2.build());
        return batch.finish().attach();
    }
    let key = match required_key(key_file).attach() {
        Ok(key) => key,
        Err(error) => {
            batch.failures.push(error);
            return batch.finish().attach();
        }
    };
    let output = match descend(&target.dir, &target.missing, true).attach() {
        Ok(dir) => dir,
        Err(error) => {
            batch.failures.push(error);
            return batch.finish().attach();
        }
    };
    for entry in batch.entries.drain(..) {
        if let Err(error) = process(&input, &output, &entry, &key).attach() {
            batch
                .failures
                .push(error.context(artifact_error::Entry2 { path: entry.input }));
        }
    }
    batch.finish().attach()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::ErrorKind};
    use tempfile::tempdir;

    #[test]
    fn sync_failure_and_competing_creation_do_not_leave_partial_data() {
        let temp = tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        let name = OsStr::new("result");
        let target = temp.path().join(name);
        assert!(publish(&dir, name, b"partial", |_| Err(ErrorKind::Other.into())).is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
        assert!(publish(&dir, name, b"private", |_| fs::write(&target, b"existing")).is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
        assert_eq!(fs::read(target).unwrap(), b"existing");
    }
}
