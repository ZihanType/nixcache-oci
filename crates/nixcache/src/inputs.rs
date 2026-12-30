//! 工作流适配器提供的运行信息、信任根和本次命令的观测选项。
use crate::options::error::cli_error;
use error2::prelude::*;
use std::{env, fs, path::PathBuf};

use clap::{Args, Error, error::ErrorKind};
use nixcache_core::{JobId, Repository, RunAttempt, RunId};
use nixcache_ghcr::GhcrConfig;

use crate::{
    logging::LogLevel,
    options::{CliError, args::parsed_args},
};

pub use nixcache_core::PublicKey;

#[derive(Args, Debug, Default)]
pub struct Inputs {
    #[arg(long, global = true)]
    pub expect_systems: Option<String>,
    #[arg(long, global = true)]
    pub receipt_attempts: Option<String>,
    /// 由调用方独立核对的 Nix 签名公钥
    #[arg(long, global = true)]
    pub public_key: Option<PublicKey>,
    /// 发起工作流的仓库，区分于缓存包所属仓库
    #[arg(long, global = true)]
    pub run_repository: Option<Repository>,
    #[arg(long, global = true)]
    pub run_id: Option<RunId>,
    #[arg(long, global = true)]
    pub run_attempt: Option<RunAttempt>,
    #[arg(long, global = true)]
    pub job: Option<JobId>,
    #[arg(long, global = true)]
    pub runner_name: Option<String>,
    #[arg(long, global = true)]
    pub runner_os: Option<String>,
    #[arg(long, global = true)]
    pub runner_arch: Option<String>,
    #[arg(long, global = true)]
    pub input_id_file: Option<PathBuf>,
    #[arg(long, global = true)]
    pub source_ref_file: Option<PathBuf>,
    #[arg(long, global = true)]
    pub metadata_cache_dir: Option<PathBuf>,
    #[arg(long, global = true)]
    pub operations: Option<PathBuf>,
    #[arg(long, global = true)]
    pub upload_journal: Option<PathBuf>,
    #[arg(long, global = true)]
    pub private_metrics: bool,
    #[arg(long, global = true)]
    pub progress_file: Option<PathBuf>,
    /// 本机运行日志级别，仅写入标准错误。GitHub Actions 始终关闭运行日志
    #[arg(long, global = true, value_enum, default_value_t)]
    pub log_level: LogLevel,
    /// 只在发生故障时新建私有诊断文件，由调用方加密交付
    #[arg(long, global = true)]
    pub diagnostic_output: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) artifact_key: ArtifactSource,
}

#[derive(Args)]
struct ArtifactFields {
    #[arg(long, global = true, conflicts_with = "artifact_key_stored")]
    artifact_key_file: Option<PathBuf>,
    #[arg(long, global = true)]
    artifact_key_stored: bool,
}

#[derive(Debug, Default)]
pub(crate) enum ArtifactSource {
    #[default]
    Unspecified,
    File(PathBuf),
    Stored,
}
parsed_args!(ArtifactSource, ArtifactFields);
impl TryFrom<ArtifactFields> for ArtifactSource {
    type Error = Error;
    fn try_from(raw: ArtifactFields) -> Result<Self, Error> {
        match (raw.artifact_key_file, raw.artifact_key_stored) {
            (Some(path), false) => Ok(Self::File(path)),
            (None, true) => Ok(Self::Stored),
            (None, false) => Ok(Self::Unspecified),
            (Some(_), true) => Err(Error::raw(
                ErrorKind::ArgumentConflict,
                "只能选择一种附件密钥来源",
            )),
        }
    }
}

impl Inputs {
    pub fn transport(&self) -> GhcrConfig {
        GhcrConfig {
            metadata_cache_dir: self.metadata_cache_dir.clone(),
            operations: self.operations.clone(),
            upload_journal: self.upload_journal.clone(),
            private_metrics: self.private_metrics,
            source_repository: self.run_repository.clone(),
            ..Default::default()
        }
    }

    pub fn public_key(&self) -> Result<&PublicKey, CliError> {
        self.public_key.as_ref().context(cli_error::MissingKey2)
    }

    pub fn validate(&self) -> Result<(), CliError> {
        // CI 的编号只能来自当前作业，独立修复来源另行传递并与加密附件核对。
        if in_actions() {
            if let Some(repo) = &self.run_repository
                && env::var("GITHUB_REPOSITORY")
                    .is_ok_and(|actual| !repo.eq_ignore_ascii_case(&actual))
            {
                return cli_error::RunMismatch2 {
                    value: "GITHUB_REPOSITORY",
                }
                .fail();
            }
            for (name, supplied) in [
                ("GITHUB_RUN_ID", self.run_id.map(|n| n.to_string())),
                (
                    "GITHUB_RUN_ATTEMPT",
                    self.run_attempt.map(|n| n.to_string()),
                ),
                ("GITHUB_JOB", self.job.as_ref().map(ToString::to_string)),
                ("RUNNER_NAME", self.runner_name.clone()),
                ("RUNNER_OS", self.runner_os.clone()),
                ("RUNNER_ARCH", self.runner_arch.clone()),
            ] {
                if let Some(expected) = supplied
                    && env::var(name).is_ok_and(|actual| actual != expected)
                {
                    return cli_error::RunMismatch2 { value: name }.fail();
                }
            }
        }
        Ok(())
    }

    pub(crate) fn input(&self) -> Result<Option<String>, CliError> {
        read_field(&self.input_id_file).attach()
    }
    pub(crate) fn source_ref(&self) -> Result<Option<String>, CliError> {
        read_field(&self.source_ref_file).attach()
    }
}

fn read_field(path: &Option<PathBuf>) -> Result<Option<String>, CliError> {
    path.as_ref()
        .map(|path| {
            let text = fs::read_to_string(path).context(cli_error::Io2)?;
            let field = text.trim();
            if field.is_empty() {
                return cli_error::EmptyRunField2.fail();
            }
            if field.contains(['\n', '\r']) {
                return cli_error::MultilineRunField2.fail();
            }
            Ok(field.to_owned())
        })
        .transpose()
}

pub fn in_actions() -> bool {
    env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn run_field_distinguishes_missing_unreadable_empty_and_multiline() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("input");
        let read = || read_field(&Some(file.clone()));
        assert!(read_field(&None).unwrap().is_none());
        assert!(matches!(read(), Err(CliError::Io { .. })));
        fs::write(&file, "  \n").unwrap();
        assert!(matches!(read(), Err(CliError::EmptyRunField { .. })));
        fs::write(&file, "one\ntwo").unwrap();
        assert!(matches!(read(), Err(CliError::MultilineRunField { .. })));
        fs::write(&file, "one\n").unwrap();
        assert_eq!(read().unwrap().as_deref(), Some("one"));
    }
}
