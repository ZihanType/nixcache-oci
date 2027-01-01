//! 常驻服务只保存允许公开给本机用户的字段。写入和清理均在独立线程完成。
use error2::prelude::*;
use nixcache_core::{diagnostic, local_notice, widen};
use serde::Serialize;
use std::{
    fs::{self, DirBuilder, Permissions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    panic::Location,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tempfile::Builder;
use time::UtcDateTime;
use tokio::{
    sync::mpsc::{self, Sender},
    time::interval,
};

use super::{
    error::{ProxyError, proxy_error},
    health::Failure,
};

const LIMIT: u64 = 10 << 20;
const AGE: Duration = Duration::from_hours(168);
const PREFIX: &str = "failure-";

#[derive(Serialize)]
struct Event {
    time: i64,
    invocation: Option<String>,
    #[serde(flatten)]
    failure: Failure,
    file: &'static str,
    line: u32,
}

pub(super) struct Journal(Sender<Event>);
impl Journal {
    pub(super) fn start(path: PathBuf) -> Arc<Self> {
        let (sender, mut receiver) = mpsc::channel(128);
        tokio::spawn(async move {
            let mut cleanup = interval(Duration::from_hours(1));
            loop {
                let event = tokio::select! {
                    _=cleanup.tick()=>None,
                    item=receiver.recv()=>match item { Some(value)=>Some(value),None=>break },
                };
                let directory = path.clone();
                match tokio::task::spawn_blocking(move || update(&directory, event, LIMIT)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => diagnostic!(
                        "本机代理故障记录维护失败\n{}",
                        error.backtrace().error_message()
                    ),
                    Err(error) => local_notice!("本机代理故障记录任务失败，{error}"),
                }
            }
        });
        Arc::new(Self(sender))
    }

    pub(super) fn record(
        &self,
        run: Option<&str>,
        failure: Failure,
        location: &'static Location<'static>,
    ) {
        let event = Event {
            time: UtcDateTime::now().unix_timestamp(),
            invocation: run.map(str::to_owned),
            failure,
            file: location.file(),
            line: location.line(),
        };
        if let Err(error) = self.0.try_send(event) {
            local_notice!("本机代理故障记录未能写入，{error}");
        }
    }
}

fn update(dir: &Path, event: Option<Event>, limit: u64) -> Result<(), ProxyError> {
    if !dir.is_absolute() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput).context(proxy_error::Io2));
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .context(proxy_error::Io2)?;
    if !fs::symlink_metadata(dir)
        .context(proxy_error::Io2)?
        .is_dir()
    {
        return Err(io::Error::from(io::ErrorKind::NotADirectory).context(proxy_error::Io2));
    }
    fs::set_permissions(dir, Permissions::from_mode(0o700)).context(proxy_error::Io2)?;
    let bytes = event
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()
        .context(proxy_error::Encode2)?;
    let mut remaining = limit.saturating_sub(bytes.as_ref().map_or(0, |b| widen(b.len())));
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).context(proxy_error::Io2)? {
        let entry = entry.context(proxy_error::Io2)?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix(PREFIX))
            .and_then(|s| s.strip_suffix(".json"))
        else {
            continue;
        };
        if id.len() != 16
            || !id.bytes().all(|c| c.is_ascii_alphanumeric())
            || !entry.file_type().context(proxy_error::Io2)?.is_file()
        {
            continue;
        }
        let meta = entry.metadata().context(proxy_error::Io2)?;
        files.push((
            meta.modified().context(proxy_error::Io2)?,
            entry.path(),
            meta.len(),
        ));
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    let now = SystemTime::now();
    for (time, path, size) in files {
        if now.duration_since(time).is_ok_and(|age| age >= AGE) || size > remaining {
            fs::remove_file(path).context(proxy_error::Io2)?;
        } else {
            remaining = remaining.saturating_sub(size);
        }
    }
    if let Some(bytes) = bytes {
        let mut file = Builder::new()
            .prefix(PREFIX)
            .rand_bytes(16)
            .suffix(".json")
            .tempfile_in(dir)
            .context(proxy_error::Io2)?;
        file.write_all(&bytes).context(proxy_error::Io2)?;
        file.keep().map_err(|e| e.error).context(proxy_error::Io2)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::health::{Phase, Reason};
    use axum::http::StatusCode;
    use std::fs::File;
    use tempfile::tempdir;

    #[test]
    fn permissions_expiry_and_combined_size() {
        let home = tempdir().unwrap();
        let dir = home.path().join("diagnostics");
        let write = |limit| {
            update(
                &dir,
                Some(Event {
                    time: 1,
                    invocation: Some("A".into()),
                    file: "proxy.rs",
                    line: 10,
                    failure: Failure {
                        phase: Phase::Refresh,
                        reason: Reason::Registry {
                            status: StatusCode::FORBIDDEN,
                        },
                    },
                }),
                limit,
            )
            .unwrap()
        };
        write(LIMIT);
        let first = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let meta = first.metadata().unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert!(fs::read_to_string(&first).unwrap().contains("403"));
        write(meta.len());
        assert!(!first.exists());
        let only = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        File::options()
            .write(true)
            .open(&only)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let unrelated = dir.join("unrelated");
        fs::write(&unrelated, b"private").unwrap();
        update(&dir, None, LIMIT).unwrap();
        assert!(!only.exists() && unrelated.exists());
    }
}
