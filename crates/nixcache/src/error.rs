use error2::prelude::*;
use nixcache_core::Repository;
use nixcache_core::error::core_error;
use nixcache_core::json::JsonError;
use nixcache_core::json::json_error;
use std::{fmt, io, num::ParseIntError, process::ExitStatus};

use crate::retention::RetentionError;
use crate::validation::{
    ArchiveError, ExportError, InitializationError, ProductionError, RebuildError, ReceiptError,
    VerificationError,
};
use crate::{nix::discovery::FlakeErrors, server::ProxyError};
use nixcache_core::{CoreError, StorePath, TypeError};
use nixcache_ghcr::OciError;
use thiserror::Error;

use crate::{
    artifact::ArtifactError, inventory::InventoryError, metrics::MetricsError, options::CliError,
    report::ReportError,
};

/// 失败原因逐项保留，公开文本由每个具体投影的 Display 控制。
#[derive(Debug)]
pub struct Failures<T>(Vec<T>);

impl<T> Failures<T> {
    pub(crate) fn from_vec(items: Vec<T>) -> Option<Self> {
        (!items.is_empty()).then_some(Self(items))
    }
    pub fn items(&self) -> &[T] {
        &self.0
    }
}
impl<T: fmt::Display> fmt::Display for Failures<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, failure) in self.0.iter().enumerate() {
            write!(f, "\n{}. {failure}", index.saturating_add(1))?;
        }
        Ok(())
    }
}

#[derive(Debug, Copy, Clone, strum::Display)]
pub enum NixCommand {
    #[strum(serialize = "nix eval builtins.currentSystem")]
    CurrentSystem,
    #[strum(serialize = "nix path-info")]
    PathInfo,
    #[strum(serialize = "nix store dump-path")]
    DumpPath,
    #[strum(serialize = "nix")]
    Verify,
    #[strum(serialize = "nix-store")]
    Restore,
}

/// 外部输出可能夹带凭据。仅供适配器匹配已知语句，不能被诊断或 Debug 直接展开。
pub struct CommandStderr(Vec<u8>);
impl From<Vec<u8>> for CommandStderr {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}
impl fmt::Debug for CommandStderr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CommandStderr(..)")
    }
}
impl CommandStderr {
    pub(crate) fn contains_line(&self, known: &str) -> bool {
        self.0
            .split(|b| *b == b'\n')
            .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == known.as_bytes())
    }
}

#[derive(Error, Debug)]
pub enum NixExecError {
    #[error("Nix CLI process execution failed: {0}")]
    Process(#[from] io::Error),

    #[error("Nix command '{command}' exited with failure status {status}")]
    ExitFailure {
        command: NixCommand,
        status: ExitStatus,
        stderr: CommandStderr,
    },

    #[error(transparent)]
    Path(#[from] TypeError),
    #[error("路径 {0} 缺少有效的 NAR 散列")]
    InvalidHash(StorePath),
    #[error("路径 {0} 缺少有效的 NAR 大小")]
    MissingSize(StorePath),
    #[error("路径 {0} 未返回元数据")]
    MissingMetadata(StorePath),
    #[error("路径映射键 {key} 与记录中的路径 {path} 冲突")]
    ConflictingPath {
        key: Box<StorePath>,
        path: Box<StorePath>,
    },
    #[error("路径信息列表的第 {0} 条记录缺少路径")]
    MissingPath(usize),
    #[error("同一路径的元数据不一致 {0}")]
    ConflictingMetadata(StorePath),
    #[error("无法读取 nix store dump-path 的标准输出")]
    MissingDumpStdout,
}

#[derive(Error, Debug)]
pub enum NarInfoParseError {
    #[error("Invalid / unexpected store path '{0}'")]
    InvalidStorePath(String),

    #[error("Invalid integer field in narinfo: {0}")]
    InvalidNumber(#[from] ParseIntError),
}

#[derive(Error, Debug)]
pub enum CompressionError {
    #[error("导出 NAR 的字节数溢出")]
    LengthOverflow,
    #[error("Zstd compression stream failure: {0}")]
    Zstd(#[from] io::Error),
}

#[derive(Error, Debug)]
pub enum SigningError {
    #[error("Signing key file I/O failure: {0}")]
    Io(#[from] io::Error),

    #[error("Invalid base64 encoding in signing key: {0}")]
    Base64(#[from] base64::DecodeError),
}

#[derive(Error, Debug)]
pub enum BuilderError {
    #[error(transparent)]
    Production(#[from] ProductionError),
    #[error(transparent)]
    Receipt(#[from] ReceiptError),
    #[error(transparent)]
    Retention(#[from] RetentionError),
    #[error(transparent)]
    Initialization(#[from] InitializationError),
    #[error(transparent)]
    Rebuild(#[from] RebuildError),
    #[error(transparent)]
    Archive(#[from] ArchiveError),
    #[error(transparent)]
    Verification(#[from] VerificationError),
    #[error(transparent)]
    Export(#[from] ExportError),

    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error(transparent)]
    Inventory(#[from] InventoryError),
    #[error(transparent)]
    Report(#[from] ReportError),
    #[error(transparent)]
    Metrics(#[from] MetricsError),
    #[error(transparent)]
    Flake(#[from] FlakeErrors),
    #[error(transparent)]
    Server(Box<ProxyError>),

    #[error(transparent)]
    Nix(#[from] NixExecError),

    #[error(transparent)]
    NarInfo(#[from] NarInfoParseError),

    #[error(transparent)]
    Compression(#[from] CompressionError),

    #[error(transparent)]
    Signing(#[from] SigningError),

    #[error(transparent)]
    Core(#[from] CoreError),

    #[error(transparent)]
    Oci(#[from] OciError),

    #[error(transparent)]
    Cli(#[from] CliError),

    #[error(
        "GHCR 缓存包 {repo}/nix-cache 当前为 public（公开），要求 private（私有）。请用 playwright-cli 在 Package settings 核对原名包。若允许切换，请设为 Private 后重新运行 nixcache init。无法切换或核实时请停止，不要改用其他包名。"
    )]
    InitPackagePublic { repo: Repository },

    #[error(
        "GHCR 缓存包 {repo}/nix-cache 当前为 internal（企业内部可见），初始化要求 private（私有）。请让管理员在 Package settings 将可见性设为 Private，确认 Actions 访问权限后重新运行 nixcache init。"
    )]
    InitPackageInternal { repo: Repository },

    #[error(
        "无法确认 GHCR 缓存包 {repo}/nix-cache 的可见性。请核对目标仓库名、令牌的包读取权限和 Actions 访问权限。若刚建包，请稍后重新运行 nixcache init。"
    )]
    InitVisibilityUnavailable { repo: Repository },

    #[error("I/O error during builder execution: {0}")]
    Io(#[from] io::Error),

    #[error("Task join error: {0}")]
    Join(#[from] tokio::task::JoinError),

    #[error(transparent)]
    Json(#[from] JsonError),
}

impl From<ProxyError> for BuilderError {
    fn from(error: ProxyError) -> Self {
        Self::Server(Box::new(error))
    }
}
impl From<TypeError> for BuilderError {
    fn from(err: TypeError) -> Self {
        Self::Core(err.context(core_error::Type2))
    }
}

impl From<base64::DecodeError> for BuilderError {
    fn from(err: base64::DecodeError) -> Self {
        Self::Signing(SigningError::Base64(err))
    }
}

impl From<serde_json::Error> for BuilderError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error.context(json_error::Encode2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_require_and_display_every_item() {
        assert!(Failures::<&str>::from_vec(vec![]).is_none());
        let failures = Failures::from_vec(vec!["first", "second"]).unwrap();
        assert_eq!(failures.to_string(), "\n1. first\n2. second");
    }

    #[cfg(unix)]
    #[test]
    fn external_output_is_not_diagnostic_text() {
        use std::os::unix::process::ExitStatusExt;
        let stderr = CommandStderr::from(b"credential-example\nknown reason\r\n".to_vec());
        assert!(stderr.contains_line("known reason"));
        assert!(!stderr.contains_line("reason"));
        let failure = NixExecError::ExitFailure {
            command: NixCommand::PathInfo,
            status: ExitStatus::from_raw(256),
            stderr,
        };
        for text in [failure.to_string(), format!("{failure:?}")] {
            assert!(!text.contains("credential-example"));
        }
    }
}
