//! CI 验收只接受冻结的回执来源。公开摘要与独立复核使用不同交付路径。
use std::{
    collections::BTreeMap,
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    process::Command,
    result,
    time::{Duration, Instant},
};

use error2::prelude::*;
use nixcache_core::{RunAttempt, SystemArch, diagnostic, json::from_str, public_warning};
use rustix::fs::statvfs;
use tempfile::tempdir_in;

use super::{Level, Result, Stats, workflow_error};
use crate::{
    artifact::{ArtifactError, artifact_error},
    display::{elapsed, seconds},
    inputs::{Inputs, in_actions},
    list::format_bytes,
};

fn check_space(
    level: Level,
    peak: u64,
    free: impl Fn() -> Result<u64>,
    clean: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    if level == Level::Incremental {
        return Ok(false);
    }
    // 串行恢复最大闭包，并为临时数据和索引额外保留 1 GiB。
    let needed = peak
        .checked_add(1 << 30)
        .context(workflow_error::SpaceOverflow2)?;
    if free().attach()? >= needed {
        return Ok(false);
    }
    clean().attach()?;
    let available = free().attach()?;
    if available < needed {
        return workflow_error::InsufficientSpace2 { needed, available }.fail();
    }
    Ok(true)
}
pub(super) fn prepare(
    stats: &Stats,
    ctx: &Inputs,
    input: &Path,
    ci: bool,
) -> Result<Option<Duration>> {
    if let Some(raw) = &ctx.receipt_attempts {
        let expected: BTreeMap<SystemArch, RunAttempt> =
            from_str(raw).context(workflow_error::Decode2)?;
        if expected != stats.attempts {
            return workflow_error::SourceSelection2.fail();
        }
    } else if ci {
        return workflow_error::MissingSources2.fail();
    }
    if !ci {
        return Ok(None);
    }
    let start = Instant::now();
    let cleaned = check_space(
        stats.level,
        stats.peak_bytes,
        || {
            let stat = statvfs(input)
                .map_err(io::Error::from)
                .context(workflow_error::Io2)?;
            stat.f_bavail
                .checked_mul(stat.f_frsize)
                .context(workflow_error::SpaceOverflow2)
        },
        || {
            // 仅适用于 GitHub 的一次性 Linux Runner。自管主机和本机不动任何目录。
            if cfg!(target_os = "linux")
                && in_actions()
                && env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted")
            {
                let status = Command::new("sudo")
                    .args([
                        "rm",
                        "-rf",
                        "/usr/local/lib/android",
                        "/usr/share/dotnet",
                        "/opt/ghc",
                    ])
                    .output()
                    .context(workflow_error::Io2)?
                    .status;
                if !status.success() {
                    diagnostic!("托管 Runner 空间整理失败，{status}");
                }
            }
            Ok(())
        },
    )
    .attach()?;
    Ok(cleaned.then(|| start.elapsed()))
}
pub(super) fn report(path: &Path, s: &Stats, cleanup: Option<Duration>, total: Duration) {
    let timing = &s.timing;
    let level = match s.level {
        Level::Full => "完整",
        Level::Incremental => "增量",
    };
    let mut rows = vec![
        "### 原始快照验收\n\n| 项目 | 结果 |\n|---|---:|".to_owned(),
        format!("| 验收级别 | {level} |"),
        format!(
            "| 验收范围 | {} 个平台，其中 {} 个构建未完成，{} 个仅有构建依赖 |",
            s.platforms,
            s.partial_platforms,
            s.dependency_only.len()
        ),
        format!("| 原始快照检查 | {} 秒 |", seconds(timing.snapshot_ms)),
        format!(
            "| 去重后的私有路径与归档 | {} 条路径，{} 份归档 |",
            s.private_paths, s.private_count
        ),
        format!(
            "| 私有归档检查 | 正文 {} 次，受控清单 {} 次，{} 秒 |",
            timing.blob_checks,
            timing.manifest_checks,
            seconds(timing.heads_ms)
        ),
    ];
    if let Some(f) = &s.faults {
        rows.push(format!(
            "| **验收失败** | 缺失 {}，鉴权失败 {}，超时 {}，服务故障 {}，内容冲突 {} |",
            f.missing, f.authentication, f.timeout, f.transient, f.conflict
        ));
    } else {
        rows.push(format!(
            "| 平台探针验证 | {} 秒 |",
            seconds(timing.probe_ms)
        ));
        rows.push(if s.platforms == s.dependency_only.len() {
            "| 运行时闭包 | 没有成功的系统根产物，无需恢复 |".into()
        } else if s.level == Level::Full {
            format!(
                "| 运行时闭包恢复及验证 | {} 秒 |",
                seconds(timing.runtime_ms)
            )
        } else {
            format!("| 运行时变化归档验证 | {} 秒 |", seconds(timing.stream_ms))
        });
        rows.push(format!("| 校验归档 | {} 个 |", s.archives));
    }
    let bytes = u128::from(timing.stream_bytes)
        .checked_add(u128::from(timing.proxy_bytes))
        .expect("两个 u64 的和不超过 u128");
    rows.push(format!("| 归档实际下载量 | {} |", format_bytes(bytes)));
    rows.push(format!(
        "| 磁盘清理 | {} |",
        cleanup.map_or_else(|| "已跳过".to_owned(), |v| format!("{} 秒", elapsed(v)))
    ));
    rows.push(format!("| **验收总耗时** | **{} 秒** |", elapsed(total)));
    if let Err(error) = OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{}", rows.join("\n")))
    {
        diagnostic!(
            "写入验收摘要失败，{}",
            error
                .context(workflow_error::Io2)
                .backtrace()
                .error_message()
        );
        public_warning!("::warning::验收摘要交付失败。");
    }
}
pub(super) fn handoff(
    dir: &Path,
    snapshot: &Path,
    diagnostic: &Path,
) -> result::Result<(), ArtifactError> {
    let parent = dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = tempdir_in(parent).context(artifact_error::Io2)?;
    for (file, name) in [
        (snapshot, "snapshot.enc"),
        (diagnostic, "verify-diagnostic.enc"),
    ] {
        fs::copy(file, tmp.path().join(name)).context(artifact_error::Io2)?;
    }
    if dir.try_exists().context(artifact_error::Io2)? {
        return artifact_error::InvalidPath2.fail();
    }
    fs::rename(tmp.path(), dir).context(artifact_error::Io2)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    #[test]
    fn full_rechecks_space_only_when_needed() {
        let count = Cell::new(0u32);
        let clean = || {
            count.set(count.get().checked_add(1).unwrap());
            Ok(())
        };
        assert!(!check_space(Level::Incremental, u64::MAX, || panic!(), clean).unwrap());
        assert!(!check_space(Level::Full, 100, || Ok(1 << 32), clean).unwrap());
        assert!(
            check_space(
                Level::Full,
                100,
                || Ok(if count.get() == 0 { 0 } else { 1 << 32 }),
                clean
            )
            .unwrap()
        );
        assert!(check_space(Level::Full, 100, || Ok(0), clean).is_err());
        assert_eq!(count.get(), 2);
        assert!(check_space(Level::Full, u64::MAX, || Ok(0), clean).is_err());
    }
}
