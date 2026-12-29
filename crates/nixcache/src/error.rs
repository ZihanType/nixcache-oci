use nixcache_core::json::JsonError;
use std::{io, num::ParseIntError, process::ExitStatus};

use crate::retention::RetentionError;
use crate::validation::{
    ArchiveError, ExportError, InitializationError, ProductionError, RebuildError, ReceiptError,
    VerificationError,
};
use crate::{nix::discovery::FlakeErrors, server::ProxyError};
use nixcache_core::{CoreError, TypeError};
use nixcache_ghcr::OciError;
use thiserror::Error;

use crate::{
    artifact::ArtifactError, inventory::InventoryError, metrics::MetricsError, options::CliError,
    report::ReportError,
};

#[derive(Error, Debug)]
pub enum NixExecError {
    #[error("Nix CLI process execution failed: {0}")]
    Process(#[from] io::Error),

    #[error("Nix command '{command}' exited with failure status {status}:\n{stderr}")]
    ExitFailure {
        command: String,
        status: ExitStatus,
        stderr: String,
    },

    #[error(transparent)]
    Path(#[from] TypeError),
    #[error("路径 {0} 缺少有效的 NAR 散列")]
    InvalidHash(String),
    #[error("路径 {0} 缺少有效的 NAR 大小")]
    MissingSize(String),
    #[error("路径 {0} 未返回元数据")]
    MissingMetadata(String),
    #[error("路径映射键 {key} 与记录中的路径 {path} 冲突")]
    ConflictingPath { key: String, path: String },
    #[error("同一路径的元数据不一致 {0}")]
    ConflictingMetadata(String),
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
    InitPackagePublic { repo: String },

    #[error(
        "GHCR 缓存包 {repo}/nix-cache 当前为 internal（企业内部可见），初始化要求 private（私有）。请让管理员在 Package settings 将可见性设为 Private，确认 Actions 访问权限后重新运行 nixcache init。"
    )]
    InitPackageInternal { repo: String },

    #[error(
        "无法确认 GHCR 缓存包 {repo}/nix-cache 的可见性。请核对目标仓库名、令牌的包读取权限和 Actions 访问权限。若刚建包，请稍后重新运行 nixcache init。"
    )]
    InitVisibilityUnavailable { repo: String },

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
        Self::Core(CoreError::Type(err))
    }
}

impl From<base64::DecodeError> for BuilderError {
    fn from(err: base64::DecodeError) -> Self {
        Self::Signing(SigningError::Base64(err))
    }
}

impl From<serde_json::Error> for BuilderError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(JsonError::Encode(error))
    }
}
