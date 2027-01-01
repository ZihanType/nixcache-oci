//! 使用 Runner 显式提供的阶段边界。计时失败不覆盖被观测任务的结论。
mod operations;

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use clap::{ArgAction, Args, Subcommand, ValueEnum};
use error2::prelude::*;
use nixcache_core::{
    RunAttempt, diagnostic,
    json::{from_slice, json_error},
    public_warning,
};
pub(crate) use operations::{Phase, Requests, collect, rows};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::to_vec;
use tempfile::NamedTempFile;

use crate::{
    BuilderError,
    artifact::{artifact_error, write_new},
    diagnostic::render,
    error::builder_error,
    inputs::Inputs,
    metrics::metrics_error,
};

#[derive(Args, Debug)]
pub struct StageArgs {
    #[arg(long)]
    directory: PathBuf,
    #[arg(long)]
    summary: Option<PathBuf>,
    #[arg(value_enum)]
    stage: Stage,
    #[command(subcommand)]
    event: Event,
}

#[derive(Debug, Subcommand)]
enum Event {
    Start,
    End {
        #[arg(action = ArgAction::Set, value_parser = parse_success)]
        success: bool,
        /// 交付回执后按本平台密文决定是否补充代理请求统计
        #[arg(long)]
        sample: Option<PathBuf>,
    },
}

fn parse_success(raw: &str) -> Result<bool, &'static str> {
    match raw {
        "success" => Ok(true),
        "failure" | "cancelled" | "skipped" => Ok(false),
        status => status
            .parse::<u8>()
            .map(|value| value == 0)
            .map_err(|_| "未知阶段退出状态"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Stage {
    Proxy,
    Receipt,
    Renewal,
    Freeze,
    Restore,
    Verify,
    Publication,
}

impl Stage {
    fn id(self) -> &'static str {
        match self {
            Self::Proxy => "proxy",
            Self::Receipt => "receipt",
            Self::Renewal => "renewal",
            Self::Freeze => "freeze",
            Self::Restore => "restore",
            Self::Verify => "verify",
            Self::Publication => "publication",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Proxy => "代理启动",
            Self::Receipt => "回执加密和上传",
            Self::Renewal => "回执核对和发布准备",
            Self::Freeze => "提交生产快照",
            Self::Restore => "只读恢复快照",
            Self::Verify => "验收",
            Self::Publication => "统一发布",
        }
    }

    fn path(self, directory: &Path) -> PathBuf {
        if self == Self::Publication {
            directory.join("publication-start.json")
        } else {
            directory.join(format!("{}-timing.json", self.id()))
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Start {
    attempt: RunAttempt,
    started_at_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Completed {
    attempt: RunAttempt,
    started_at_ms: Option<u64>,
    finished_at_ms: u64,
    success: bool,
    elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    round_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<Requests>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phases: Option<BTreeMap<Phase, Requests>>,
}

pub(crate) fn millis(at: SystemTime) -> Result<u64, BuilderError> {
    let since = at
        .duration_since(UNIX_EPOCH)
        .context(metrics_error::Clock2)
        .context(builder_error::Metrics2)?;
    u64::try_from(since.as_millis())
        .context(metrics_error::ClockRange2)
        .context(builder_error::Metrics2)
}

pub(crate) fn read<T: DeserializeOwned>(path: &Path) -> Result<T, BuilderError> {
    let data = fs::read(path).context(builder_error::Io2)?;
    from_slice(&data).context(builder_error::Json2)
}

/// `None` 表示该项观测不可用，已单独记录诊断，不影响可信的其他统计。
pub(crate) fn observed<T>(label: &'static str, result: Result<T, BuilderError>) -> Option<T> {
    match result {
        Ok(data) => Some(data),
        Err(error) => {
            public_warning!("::warning::未取得完整的{label}。");
            diagnostic!("{label}失败，{}", render(&error));
            None
        }
    }
}

pub(crate) fn append(path: &Path, text: &str) -> Result<(), BuilderError> {
    let mut output = OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .context(builder_error::Io2)?;
    output
        .write_all(text.as_bytes())
        .context(builder_error::Io2)
}

pub(crate) fn ms(value: Option<u64>) -> String {
    value.map_or_else(|| "未知".to_owned(), |n| format!("{n} ms"))
}

fn begin(stage: Stage, directory: &Path, attempt: RunAttempt) -> Result<(), BuilderError> {
    let clock = Start {
        attempt,
        started_at_ms: millis(SystemTime::now()).attach()?,
    };
    let bytes = to_vec(&clock)
        .context(json_error::Encode2)
        .context(builder_error::Json2)?;
    write_new(&stage.path(directory), &bytes).context(builder_error::Artifact2)
}

pub(crate) fn receipt_start(directory: &Path, attempt: RunAttempt) {
    if let Err(error) = begin(Stage::Receipt, directory, attempt).attach() {
        public_warning!("::warning::回执加密传输缺少起点。");
        diagnostic!("回执计时开始失败，{}", render(&error));
    }
}

fn start_time(
    stage: Stage,
    directory: &Path,
    attempt: RunAttempt,
    now: u64,
) -> Result<u64, BuilderError> {
    let start: Start = read(&stage.path(directory)).attach()?;
    if start.attempt != attempt || start.started_at_ms > now {
        return metrics_error::Timing2
            .fail()
            .context(builder_error::Metrics2);
    }
    Ok(start.started_at_ms)
}

// 只投影构建时钟，不读取复制事件和路径。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuildEnd {
    finished_at_ms: u64,
}

impl StageArgs {
    pub(crate) fn proxy(directory: &Path, ctx: &Inputs, ready: bool) {
        if ctx.run_attempt.is_none() {
            return;
        }
        let event = if ready {
            Event::End {
                success: true,
                sample: None,
            }
        } else {
            Event::Start
        };
        let timing = Self {
            directory: directory.to_owned(),
            summary: None,
            stage: Stage::Proxy,
            event,
        };
        if let Err(error) = timing.run(ctx).attach() {
            public_warning!("::warning::无法记录代理启动耗时。");
            diagnostic!("代理启动计时失败，{}", render(&error));
        }
    }

    pub(crate) fn run(self, ctx: &Inputs) -> Result<(), BuilderError> {
        let attempt = ctx
            .run_attempt
            .context(artifact_error::MissingAttempt2)
            .context(builder_error::Artifact2)?;
        let Self {
            directory,
            summary,
            stage,
            event,
        } = self;
        let Event::End { success, sample } = event else {
            return begin(stage, &directory, attempt).attach();
        };
        if stage == Stage::Publication || (sample.is_some() && stage != Stage::Receipt) {
            return metrics_error::Mapping2
                .fail()
                .context(builder_error::Metrics2);
        }
        let now = millis(SystemTime::now()).attach()?;
        let started_at_ms = observed(
            "阶段起点",
            start_time(stage, &directory, attempt, now).attach(),
        );
        let elapsed_ms = started_at_ms.and_then(|start| now.checked_sub(start));
        let result = if success {
            "用时"
        } else {
            "未成功，已用时"
        };
        let mut text = format!(
            "### {} · 第 {attempt} 次尝试\n\n{result} {}。\n\n",
            stage.label(),
            ms(elapsed_ms)
        );
        let mut metric = Completed {
            attempt,
            started_at_ms,
            finished_at_ms: now,
            success,
            elapsed_ms,
            round_ms: None,
            delivery_ms: None,
            total: None,
            phases: None,
        };
        let phase = match stage {
            Stage::Renewal => Some(Phase::Renewal),
            Stage::Freeze => {
                metric.round_ms = observed(
                    "统一发布起点",
                    start_time(Stage::Publication, &directory, attempt, now).attach(),
                )
                .and_then(|start| now.checked_sub(start));
                text.push_str(&format!("统一发布 {}。\n\n", ms(metric.round_ms)));
                Some(Phase::Freeze)
            }
            Stage::Restore => Some(Phase::Restore),
            Stage::Verify => Some(Phase::Verify),
            Stage::Receipt => {
                if success {
                    metric.delivery_ms = observed(
                        "构建结束时刻",
                        read::<BuildEnd>(&directory.join("reuse-evidence.json")).attach(),
                    )
                    .and_then(|end| now.checked_sub(end.finished_at_ms));
                }
                text.push_str(&format!(
                    "Nix 退出至加密回执交付 {}。\n\n",
                    ms(metric.delivery_ms)
                ));
                if sample.is_some_and(|path| !path.is_file()) {
                    text.push_str("本平台缺少完整样本，保留已记录的请求。\n\n");
                    Some(Phase::Unknown)
                } else {
                    None
                }
            }
            Stage::Proxy | Stage::Publication => None,
        };
        if let Some(phase) = phase {
            let stem = if phase == Phase::Unknown {
                "operations"
            } else {
                stage.id()
            };
            let file = directory.join(format!("{stem}.private"));
            if let Some(report) = observed("GHCR 请求计量", collect(&file, |_| phase).attach())
            {
                metric.total = Some(report.total);
                metric.phases = Some(report.phases);
            }
            text.push_str(&rows(metric.total.as_ref(), metric.phases.as_ref()));
            text.push_str("\n\n");
        }
        let bytes = to_vec(&metric)
            .context(json_error::Encode2)
            .context(builder_error::Json2)?;
        let mut temp = NamedTempFile::new_in(&directory).context(builder_error::Io2)?;
        temp.write_all(&bytes).context(builder_error::Io2)?;
        temp.persist(stage.path(&directory))
            .map_err(|e| e.error.context(builder_error::Io2))?;
        if stage != Stage::Proxy
            && let Some(path) = summary
        {
            append(&path, &text).attach()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use tempfile::tempdir;

    use super::*;
    use crate::cli::{Cli, Commands};

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ResultTime {
        success: bool,
        round_ms: Option<u64>,
        elapsed_ms: Option<u64>,
        delivery_ms: Option<u64>,
    }

    #[test]
    fn timer_uses_only_same_attempt_and_observed_endpoints() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        let invoke = |attempt: &str, args: &[&str]| {
            let cli = Cli::try_parse_from(
                [
                    "nixcache",
                    "stage",
                    "--directory",
                    dir.to_str().unwrap(),
                    "--run-attempt",
                    attempt,
                ]
                .into_iter()
                .chain(args.iter().copied()),
            )
            .unwrap();
            let Commands::Stage(stage) = cli.command else {
                unreachable!()
            };
            stage.run(&cli.inputs).unwrap();
        };
        invoke("2", &["publication", "start"]);
        invoke("2", &["freeze", "start"]);
        invoke("2", &["freeze", "end", "0"]);
        let freeze: ResultTime = read(&dir.join("freeze-timing.json")).unwrap();
        assert!(freeze.success);
        assert!(freeze.round_ms.unwrap() >= freeze.elapsed_ms.unwrap());
        invoke("2", &["receipt", "start"]);
        fs::write(dir.join("reuse-evidence.json"), r#"{"finishedAtMs":1}"#).unwrap();
        invoke("2", &["receipt", "end", "success"]);
        let receipt: ResultTime = read(&dir.join("receipt-timing.json")).unwrap();
        assert!(receipt.delivery_ms.unwrap() >= receipt.elapsed_ms.unwrap());
        invoke("2", &["verify", "start"]);
        invoke("3", &["verify", "end", "failure"]);
        let verify: ResultTime = read(&dir.join("verify-timing.json")).unwrap();
        assert!(!verify.success);
        assert_eq!(verify.elapsed_ms, None);
        assert!(parse_success("256").is_err());
    }
}
