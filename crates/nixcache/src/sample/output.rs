//! 本地捕获取回执原文，工作流只接收密文和公开的捕获结果。
use std::path::{Path, PathBuf};

use clap::{Args, Error, error::ErrorKind};
use error2::prelude::*;
use nixcache_core::{SystemArch, diagnostic, public_warning};

use super::deliver;
use crate::{
    BuilderError,
    artifact::{Purpose, ReceiptView, Run, deliver_as, write_new},
    diagnostic::render,
    error::builder_error,
    inputs::Inputs,
    options::args::parsed_args,
    stage::{append, receipt_start},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum CaptureResult {
    Complete,
    Partial,
    Empty,
}
impl CaptureResult {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Empty => "empty",
        }
    }
    fn record(self, path: &Path) -> Result<(), BuilderError> {
        append(path, &format!("result={}\n", self.label())).attach()
    }
}

#[derive(Debug)]
pub enum CaptureOutput {
    Local(PathBuf),
    Workflow {
        directory: PathBuf,
        result: PathBuf,
        summary: PathBuf,
        observe: bool,
    },
}

#[derive(Args)]
struct Fields {
    /// 本机保存原始回执
    #[arg(
        long,
        conflicts_with = "delivery_directory",
        required_unless_present = "delivery_directory"
    )]
    output_receipt: Option<PathBuf>,
    /// 工作流交付密文的目录
    #[arg(long, requires_all = ["github_output", "summary", "artifact_key_file"])]
    delivery_directory: Option<PathBuf>,
    #[arg(long, requires = "delivery_directory")]
    github_output: Option<PathBuf>,
    #[arg(long, requires = "delivery_directory")]
    summary: Option<PathBuf>,
    #[arg(long, requires = "delivery_directory")]
    observe: bool,
}

parsed_args!(CaptureOutput, Fields);

impl TryFrom<Fields> for CaptureOutput {
    type Error = Error;

    fn try_from(raw: Fields) -> Result<Self, Error> {
        match (
            raw.output_receipt,
            raw.delivery_directory,
            raw.github_output,
            raw.summary,
        ) {
            (Some(path), None, None, None) if !raw.observe => Ok(Self::Local(path)),
            (None, Some(directory), Some(result), Some(summary)) => Ok(Self::Workflow {
                directory,
                result,
                summary,
                observe: raw.observe,
            }),
            _ => Err(Error::raw(
                ErrorKind::ArgumentConflict,
                "请指定唯一的回执交付方式",
            )),
        }
    }
}

impl CaptureOutput {
    pub(crate) fn occupied(&self, system: SystemArch) -> bool {
        match self {
            Self::Local(path) => path.exists(),
            Self::Workflow { directory, .. } => {
                directory.join(format!("receipt-{system}.enc")).exists()
                    || directory.join(format!("sample-{system}.enc")).exists()
            }
        }
    }

    pub(crate) fn empty(&self) -> Result<(), BuilderError> {
        if let Self::Workflow { result, .. } = self {
            CaptureResult::Empty.record(result).attach()?;
        }
        Ok(())
    }

    pub(crate) fn save(
        &self,
        session: &Path,
        ctx: &Inputs,
        view: &ReceiptView<'_>,
    ) -> Result<(), BuilderError> {
        let submission = view.submission();
        let raw = view.bytes();
        let (directory, result, summary, observe) = match self {
            Self::Local(path) => return write_new(path, raw).context(builder_error::Artifact2),
            Self::Workflow {
                directory,
                result,
                summary,
                observe,
            } => (directory, result, summary, *observe),
        };
        let receipt = &submission.receipt;
        let capture = &submission.capture;
        let system = receipt.system;
        let run = Run::new(ctx, Some(receipt.repo.clone()), Some(system))
            .context(builder_error::Artifact2)?;
        if observe {
            receipt_start(directory, receipt.origin.run_attempt);
        }
        deliver_as(
            &run,
            Purpose::Receipt,
            &directory.join(format!("receipt-{system}.enc")),
            raw,
        )
        .context(builder_error::Artifact2)?;
        let outcome = if capture.partial.is_some() {
            CaptureResult::Partial
        } else {
            CaptureResult::Complete
        };
        outcome.record(result).attach()?;
        let mut text = String::new();
        if capture.roots.is_empty() {
            text.push_str("本平台已捕获可用依赖，没有成功根产物可恢复。\n");
        }
        if capture.restores.iter().any(|(id, previous)| {
            capture
                .private
                .get(id)
                .is_some_and(|c| c.entry.nar_digest != *previous)
        }) {
            text.push_str(
                "补传采用新归档身份，旧快照不能据此复验。需重新构建并按新轮次冻结的快照验收。\n",
            );
        }
        if !text.is_empty()
            && let Err(error) = append(summary, &text).attach()
        {
            public_warning!("::warning::未能写入捕获摘要。");
            diagnostic!("捕获摘要失败，{}", render(&error));
        }
        if observe && let Err(error) = deliver(&run, directory, session, view, summary).attach() {
            public_warning!("::warning::平台观测或摘要交付失败，保留捕获结果。");
            diagnostic!("平台观测或摘要交付失败，{}", render(&error));
        }
        Ok(())
    }
}
