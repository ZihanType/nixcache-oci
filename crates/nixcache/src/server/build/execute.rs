//! 从已核实的登记结果执行一次构建。原始退出、事件是否完整、报告能否交付独立判断。
mod events;

use std::{
    collections::VecDeque,
    fs::{self, OpenOptions},
    io::{Read, Write},
    num::NonZeroU16,
    path::{Path, PathBuf},
    process::Stdio,
};

use clap::Args;
use error2::prelude::*;
use events::Events;
use nixcache_core::{Repository, SystemArch, diagnostic, public_warning, widen};
use serde_json::to_vec;
use tempfile::{TempPath, tempdir_in};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{ChildStderr, Command},
};

use super::{build_identity, graph::Plan, now, save_observation};
use crate::{
    artifact::{Purpose, Run, deliver, deliver_as, private_file, write_new},
    delegated::Supervisor,
    diagnostic::render,
    error::builder_error,
    inputs::Inputs,
    server::{
        ProxyError,
        error::{Failures, build_error, proxy_error},
    },
};

#[derive(Args, Debug)]
pub struct Build {
    #[arg(long)]
    repo: Repository,
    #[arg(long,value_parser=SystemArch::parse_strict)]
    system: SystemArch,
    #[arg(long)]
    build_targets: PathBuf,
    #[arg(long)]
    build_targets_sha256_file: PathBuf,
    #[arg(long)]
    build_session: PathBuf,
    #[arg(long)]
    output_directory: PathBuf,
    #[arg(long)]
    proxy_port: NonZeroU16,
    /// 可选的平台输出文件，只追加明确允许公开的布尔字段
    #[arg(long)]
    result_file: Option<PathBuf>,
}

const FALLBACK: usize = 1 << 20;
const MAX_COMPRESSED: u64 = 128 << 20;

struct Recording {
    events: Events,
    fallback: VecDeque<u8>,
    raw_complete: bool,
    failures: Vec<String>,
    owned: Option<TempPath>,
}

impl Recording {
    fn fail(&mut self, error: ProxyError) {
        self.raw_complete = false;
        self.failures.push(render(&error));
    }

    async fn collect(&mut self, stream: ChildStderr, path: &Path) {
        let mut file = match private_file(path).context(proxy_error::Io2) {
            Ok(file) => {
                match TempPath::try_from_path(path).context(proxy_error::Io2) {
                    Ok(owned) => self.owned = Some(owned),
                    Err(error) => self.fail(error),
                }
                Some(file)
            }
            Err(error) => {
                self.fail(error);
                None
            }
        };
        let mut stream = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            line.clear();
            match stream
                .read_until(b'\n', &mut line)
                .await
                .context(proxy_error::Io2)
            {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    self.fail(error);
                    break;
                }
            }
            // 文件系统失效后仍继续排空 stderr，保留最近的原始字节供加密交付。
            let tail = &line[line.len().saturating_sub(FALLBACK)..];
            let discard = self
                .fallback
                .len()
                .saturating_add(tail.len())
                .saturating_sub(FALLBACK);
            self.fallback.drain(..discard);
            self.fallback.extend(tail);
            if let Some(out) = &mut file
                && let Err(error) = out.write_all(&line).context(proxy_error::Io2)
            {
                self.fail(error);
                file = None;
            }
            if let Err(error) = self.events.observe(&line).attach() {
                self.failures.push(render(&error));
                self.events.timing.complete = false;
            }
        }
        if let Some(out) = file
            && let Err(error) = out.sync_all().context(proxy_error::Io2)
        {
            self.fail(error);
        }
    }
}

fn seal(run: &Run<'_>, output: &Path, bytes: &[u8]) -> Result<(), ProxyError> {
    deliver(run, output, bytes)
        .context(builder_error::Artifact2)
        .context(proxy_error::Project2)
}

async fn compress(run: &Run<'_>, path: &Path, output: &Path) -> Result<(), ProxyError> {
    let mut gzip = Command::new("gzip")
        .args(["-1", "-n", "-c", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context(proxy_error::Io2)?;
    let stream = gzip
        .stdout
        .take()
        .context(build_error::EventStream2)
        .context(proxy_error::Build2)?;
    let mut bytes = Vec::new();
    use tokio::io::AsyncReadExt;
    let mut stream = stream.take(MAX_COMPRESSED.saturating_add(1));
    let mut stderr = gzip
        .stderr
        .take()
        .context(build_error::EventStream2)
        .context(proxy_error::Build2)?;
    let mut errors = Vec::new();
    // 同时排空 stderr。超过上限时立即终止子进程，避免等待被管道阻塞的写端。
    let ((received, stopped), read_errors) = tokio::join!(
        async {
            let result = stream
                .read_to_end(&mut bytes)
                .await
                .context(proxy_error::Io2);
            let stopped = if result.is_err() || widen(bytes.len()) > MAX_COMPRESSED {
                gzip.start_kill().context(proxy_error::Io2)
            } else {
                Ok(())
            };
            drop(stream);
            (result, stopped)
        },
        stderr.read_to_end(&mut errors),
    );
    let mut failures = Vec::new();
    if let Err(error) = received {
        failures.push(error);
    }
    if widen(bytes.len()) > MAX_COMPRESSED {
        failures.push(
            build_error::CountOverflow2
                .build()
                .context(proxy_error::Build2),
        );
    }
    if let Err(error) = stopped {
        failures.push(error);
    }
    if let Err(error) = read_errors.context(proxy_error::Io2) {
        failures.push(error);
    }
    match gzip.wait().await.context(proxy_error::Io2) {
        Ok(status) if status.success() => {}
        Ok(status) => failures.push(
            build_error::Command2 {
                command: "gzip",
                status,
                stderr: errors,
            }
            .build()
            .context(proxy_error::Build2),
        ),
        Err(error) => failures.push(error),
    }
    Failures::check(failures).attach()?;
    seal(run, output, &bytes).attach()
}

struct FailureReport;

impl Build {
    fn publish(&self, name: &str, value: bool) -> Result<(), ProxyError> {
        if let Some(path) = &self.result_file {
            let mut output = OpenOptions::new()
                .append(true)
                .open(path)
                .context(proxy_error::Io2)?;
            writeln!(output, "{name}={value}").context(proxy_error::Io2)?;
        }
        Ok(())
    }

    pub async fn run(self, ctx: &Inputs) -> Result<(), ProxyError> {
        let run = Run::new(ctx, Some(self.repo.clone()), Some(self.system))
            .context(builder_error::Artifact2)
            .context(proxy_error::Project2)?;
        run.key()
            .context(builder_error::Artifact2)
            .context(proxy_error::Project2)?;
        let mut detail = Vec::new();
        let mut report = None;
        let result = self
            .execute(ctx, &run, &mut detail, &mut report)
            .await
            .attach();
        if let Err(error) = &result {
            detail.extend_from_slice(render(error).as_bytes());
        }
        if !detail.is_empty() {
            let purpose = if report.is_some() {
                Purpose::BuildFailure
            } else {
                Purpose::Diagnostic
            };
            if let Err(sealing) = deliver_as(
                &run,
                purpose,
                &self.output_directory.join("build-diagnostic.enc"),
                &detail,
            )
            .context(builder_error::Artifact2)
            .context(proxy_error::Project2)
            {
                diagnostic!("密封失败，{}", render(&sealing));
                public_warning!("无法保存加密构建诊断，本平台的失败构建不可发布。");
            } else if let Some(FailureReport) = report
                && let Err(error) = self.publish("failure-ready", true).attach()
            {
                diagnostic!("报告交付失败，{}", render(&error));
                public_warning!("无法交付构建诊断状态，本平台不可发布。");
            }
        }
        result
    }

    async fn execute(
        &self,
        ctx: &Inputs,
        run: &Run<'_>,
        detail: &mut Vec<u8>,
        report: &mut Option<FailureReport>,
    ) -> Result<(), ProxyError> {
        let (identity, system, input) =
            build_identity(ctx, &self.repo, Some(self.system)).attach()?;
        let plan = Plan::read(
            &self.build_targets,
            &identity,
            system,
            &input,
            Some(&self.build_targets_sha256_file),
        )
        .await
        .attach()?;
        let dir = &self.output_directory;
        let hook = fs::read_to_string(self.build_session.join("hook")).context(proxy_error::Io2)?;
        let scratch = tempdir_in(dir).context(proxy_error::Io2)?;
        let raw = self.build_session.join("events.pending");
        let mut recording = Recording {
            events: Events::new(self.proxy_port, now().attach()?),
            fallback: VecDeque::new(),
            raw_complete: true,
            failures: Vec::new(),
            owned: None,
        };
        let supervisor = Supervisor::new().context(proxy_error::Io2)?;
        let mut child = Command::new("nix")
            .args([
                "build",
                "--option",
                "post-build-hook",
                hook.trim(),
                "--log-format",
                "internal-json",
                "--keep-going",
                "--no-update-lock-file",
                "--json",
                "--out-link",
            ])
            .arg(dir.join("result"))
            .args(plan.selectors())
            .env_remove("ARTIFACT_KEY")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context(proxy_error::Io2)?;
        let stderr = child
            .stderr
            .take()
            .context(build_error::EventStream2)
            .context(proxy_error::Build2)?;
        let mut stdout = child
            .stdout
            .take()
            .context(build_error::EventStream2)
            .context(proxy_error::Build2)?;
        let mut bytes = Vec::new();
        use tokio::io::AsyncReadExt;
        let ((status, end), received, ()) = tokio::join!(
            async {
                (
                    supervisor.wait(&mut child).await.context(proxy_error::Io2),
                    now().attach(),
                )
            },
            stdout.read_to_end(&mut bytes),
            recording.collect(stderr, &raw),
        );
        let received = received.context(proxy_error::Io2);
        let finished = match end {
            Ok(at) => Some(at),
            Err(error) => {
                recording.failures.push(render(&error));
                None
            }
        };
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                detail.extend(recording.fallback);
                detail.extend_from_slice(&bytes);
                for trace in recording.failures {
                    detail.extend_from_slice(trace.as_bytes());
                }
                return match received {
                    Ok(_) => Err(error).attach(),
                    Err(read) => Err(Failures::pair(error, read)),
                };
            }
        };
        recording.events.finish(status.code(), finished);
        save_observation(&dir.join("reuse-evidence.json"), &recording.events.evidence);
        if !recording.raw_complete {
            public_warning!("平台原始事件流不完整，故障诊断只保留可读取的末尾字节。");
        }
        if !recording.events.timing.complete {
            public_warning!("平台构建计时记录不完整。");
        }
        if status.success() {
            // 报告落盘或后续处理失败不改变已观测到的 Nix 成功结论。
            let published = self.publish("nix-succeeded", true).attach();
            let logs = dir.join("nixcache-build-log");
            if let Err(error) = fs::create_dir(&logs).context(proxy_error::Io2) {
                detail.extend_from_slice(render(&error).as_bytes());
                public_warning!("无法保存平台构建日志。");
            } else {
                let timing = scratch.path().join("timing.json");
                let saved = to_vec(&recording.events.timing)
                    .context(proxy_error::Encode2)
                    .and_then(|data| {
                        private_file(&timing)
                            .and_then(|mut f| f.write_all(&data))
                            .context(proxy_error::Io2)
                    });
                let sealed = match saved {
                    Ok(()) => compress(run, &timing, &logs.join("timing.json.gz.enc"))
                        .await
                        .attach(),
                    Err(error) => Err(error),
                };
                if let Err(error) = sealed {
                    detail.extend_from_slice(render(&error).as_bytes());
                    public_warning!("平台构建计时记录缺失。");
                }
                if recording.raw_complete
                    && let Err(error) = compress(run, &raw, &logs.join("events.log.gz.enc"))
                        .await
                        .attach()
                {
                    detail.extend_from_slice(render(&error).as_bytes());
                    public_warning!("平台原始构建日志未能密封。");
                }
            }
            for trace in recording.failures {
                detail.extend_from_slice(trace.as_bytes());
            }
            match (published, received) {
                (Ok(()), Ok(_)) => {}
                (Err(first), Err(second)) => return Err(Failures::pair(first, second)),
                (Err(error), Ok(_)) | (Ok(()), Err(error)) => return Err(error).attach(),
            }
            write_new(&dir.join("build.json"), &bytes)
                .context(builder_error::Artifact2)
                .context(proxy_error::Project2)?;
            return Ok(());
        }
        let stdout_complete = received.is_ok();
        if let Err(error) = received {
            recording.failures.push(render(&error));
        }
        if recording.raw_complete
            && let Err(error) = fs::File::open(&raw)
                .and_then(|mut f| f.read_to_end(detail))
                .context(proxy_error::Io2)
        {
            recording.fail(error);
        }
        if !recording.raw_complete {
            detail.extend(recording.fallback);
        }
        detail.extend_from_slice(&bytes);
        for trace in recording.failures {
            detail.extend_from_slice(trace.as_bytes());
        }
        // 信号中止只有诊断，没有可用于部分发布的失败回执或交付标记。
        if status.code().is_none() {
            return Err(build_error::NixBuild2 { status }
                .build()
                .context(proxy_error::Build2));
        }
        let failed = plan.failed_report().attach().and_then(|body| {
            write_new(&dir.join("failed-build.json"), &body)
                .context(builder_error::Artifact2)
                .context(proxy_error::Project2)
        });
        match failed {
            Ok(()) if recording.raw_complete && stdout_complete => *report = Some(FailureReport),
            Ok(()) => {}
            Err(error) => detail.extend_from_slice(render(&error).as_bytes()),
        }
        Err(build_error::NixBuild2 { status }
            .build()
            .context(proxy_error::Build2))
    }
}
