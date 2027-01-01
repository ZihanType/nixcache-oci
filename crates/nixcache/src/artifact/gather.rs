//! 附带诊断不会决定原命令的退出码。代理仍在运行时只能记录已密封的位置，不能移除它的日志。
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use super::{Inputs, Result, Run, deliver, write_new};
use clap::{Args, ValueEnum};
use error2::prelude::*;
use nixcache_core::{Repository, SystemArch, public_warning};
use zeroize::Zeroizing;

#[derive(Debug, Copy, Clone, ValueEnum, PartialEq, Eq)]
enum Stage {
    Capture,
    Start,
    Preload,
    Ready,
    Stop,
    Gc,
    Inventory,
}

#[derive(Args, Debug)]
pub struct Sources {
    #[arg(long)]
    repo: Repository,
    #[arg(long,value_parser=SystemArch::parse_strict)]
    system: Option<SystemArch>,
    #[arg(long)]
    stage: Stage,
    #[arg(long)]
    output: PathBuf,
    #[arg(long)]
    trace: Option<PathBuf>,
    #[arg(long)]
    failed_log: Option<PathBuf>,
    #[arg(long)]
    build_session: Option<PathBuf>,
    #[arg(long)]
    proxy_directory: Option<PathBuf>,
    #[arg(long)]
    failed: bool,
}

fn source(path: &Path) -> io::Result<Vec<u8>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::read(path),
        Ok(_) => Err(io::Error::from(ErrorKind::InvalidInput)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn read(path: &Path) -> Vec<u8> {
    match source(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            public_warning!("::warning::无法读取一项附带诊断。");
            format!("附带诊断读取失败，{error}").into_bytes()
        }
    }
}

fn append(raw: &mut Vec<u8>, bytes: &[u8]) {
    if !bytes.is_empty() {
        if !raw.is_empty() && !raw.ends_with(b"\n") {
            raw.push(b'\n');
        }
        raw.extend_from_slice(bytes);
    }
}

impl Sources {
    pub(super) fn seal(self, ctx: &Inputs) -> Result<()> {
        let session = Run::new(ctx, Some(self.repo), self.system).attach()?;
        let mut raw = Zeroizing::new(Vec::new());
        for path in [self.failed_log, self.trace].into_iter().flatten() {
            append(&mut raw, &read(&path));
        }
        if let Some(dir) = self.build_session {
            if self.failed {
                // 保留原文件字节，损坏的 JSON 也必须能从附件里取回。
                for (name, key) in [
                    ("capture-failure.json", "captureFailure"),
                    ("restores.json", "restores"),
                ] {
                    let data = read(&dir.join(name));
                    if !data.is_empty() {
                        append(&mut raw, format!("{{\"{key}\":").as_bytes());
                        raw.extend_from_slice(data.trim_ascii());
                        raw.extend_from_slice(b"}\n");
                    }
                }
            }
            append(&mut raw, &read(&dir.join("capture-recovery.json")));
        }
        let mut consumed = Vec::new();
        let mut checkpoint = None;
        if let Some(dir) = self.proxy_directory {
            let path = dir.join("nixcache-proxy.private");
            let marker = dir.join("nixcache-proxy.delivered");
            // 捕获时先记录候选位置。只有上传步骤确认成功后才会把它提升为交付位置。
            match source(&path) {
                Ok(data) if self.stage == Stage::Capture => {
                    if !data.is_empty() {
                        checkpoint = Some((dir.join("nixcache-proxy.pending"), data.len()));
                    }
                    append(&mut raw, &data);
                }
                Ok(data) => {
                    let prior = read(&marker);
                    let from = if prior.is_empty() {
                        0
                    } else {
                        match usize::from_str_radix(&String::from_utf8_lossy(&prior), 16) {
                            Ok(offset) if offset <= data.len() => offset,
                            _ => {
                                public_warning!("::warning::无法核实代理诊断位置，保留完整记录。");
                                0
                            }
                        }
                    };
                    append(&mut raw, &data[from..]);
                    consumed.extend([path, marker]);
                }
                Err(error) => {
                    public_warning!("::warning::读取代理故障记录失败，保留原文件。");
                    append(
                        &mut raw,
                        format!("读取代理故障记录失败，{error}").as_bytes(),
                    );
                }
            }
            if self.stage != Stage::Capture {
                let log = dir.join("nixcache-proxy.log");
                match source(&log) {
                    Ok(bytes) => {
                        append(&mut raw, &bytes);
                        consumed.push(log);
                    }
                    Err(error) => {
                        public_warning!("::warning::读取代理日志失败，保留原文件。");
                        append(&mut raw, format!("读取代理日志失败，{error}").as_bytes());
                    }
                }
            }
        }
        if self.failed && raw.is_empty() {
            append(
                &mut raw,
                format!("阶段 {:?} 失败，未提供错误文本。", self.stage).as_bytes(),
            );
        }
        if !raw.is_empty() {
            deliver(&session, &self.output, &raw).attach()?;
            if let Some((marker, bytes)) = checkpoint {
                write_new(&marker, format!("{bytes:x}").as_bytes()).attach()?;
            }
        }
        for path in consumed {
            if let Err(e) = fs::remove_file(path)
                && e.kind() != ErrorKind::NotFound
            {
                public_warning!("::warning::无法清理已密封的代理诊断。");
            }
        }
        Ok(())
    }
}
