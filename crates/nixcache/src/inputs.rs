//! 工作流适配器提供的运行信息、信任根和本次命令的观测选项。
use std::{env, fs, path::PathBuf, str::FromStr};

use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Args, Error, error::ErrorKind};
use nixcache_core::{JobId, RunAttempt, RunId};
use nixcache_ghcr::GhcrConfig;

use crate::options::{CliError, args::parsed_args};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey(String);
impl FromStr for PublicKey {
    type Err = CliError;
    fn from_str(key: &str) -> Result<Self, Self::Err> {
        let valid = key.split_once(':').is_some_and(|(name, encoded)| {
            !name.is_empty()
                && !name.contains(char::is_whitespace)
                && !name.contains(char::is_control)
                && STANDARD.decode(encoded).is_ok_and(|raw| raw.len() == 32)
        });
        if !valid {
            return Err(CliError::InvalidKey);
        }
        Ok(Self(key.to_owned()))
    }
}
impl PublicKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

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
    pub run_repository: Option<String>,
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

    pub fn public_key(&self) -> Result<&str, CliError> {
        self.public_key
            .as_ref()
            .map(PublicKey::as_str)
            .ok_or(CliError::MissingKey)
    }

    pub fn validate(&self) -> Result<(), CliError> {
        // CI 的编号只能来自当前作业，独立修复来源另行传递并与加密附件核对。
        if in_actions() {
            for (name, supplied) in [
                ("GITHUB_REPOSITORY", self.run_repository.clone()),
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
                    return Err(CliError::RunMismatch(name));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn input(&self) -> Result<Option<String>, CliError> {
        read_field(&self.input_id_file)
    }
    pub(crate) fn source_ref(&self) -> Result<Option<String>, CliError> {
        read_field(&self.source_ref_file)
    }
}

fn read_field(path: &Option<PathBuf>) -> Result<Option<String>, CliError> {
    path.as_ref()
        .map(|path| {
            let text = fs::read_to_string(path)?;
            let field = text.trim();
            if field.is_empty() {
                return Err(CliError::EmptyRunField);
            }
            if field.contains(['\n', '\r']) {
                return Err(CliError::MultilineRunField);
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
        assert!(matches!(read(), Err(CliError::Io(_))));
        fs::write(&file, "  \n").unwrap();
        assert!(matches!(read(), Err(CliError::EmptyRunField)));
        fs::write(&file, "one\ntwo").unwrap();
        assert!(matches!(read(), Err(CliError::MultilineRunField)));
        fs::write(&file, "one\n").unwrap();
        assert_eq!(read().unwrap().as_deref(), Some("one"));
    }
}
