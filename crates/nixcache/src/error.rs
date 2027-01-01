use error2::prelude::*;
use nixcache_core::Repository;
use nixcache_core::json::JsonError;
use nixcache_core::private_diagnostic;
use std::{fmt, io, process::ExitStatus};

use crate::retention::RetentionError;
use crate::validation::{
    ArchiveError, ExportError, InitializationError, ProductionError, RebuildError, ReceiptError,
    VerificationError,
};
use crate::{credentials::CredentialError, nix::discovery::FlakeErrors};
use nixcache_core::{CoreError, StorePath, TypeError};
use nixcache_ghcr::OciError;

use crate::{
    artifact::ArtifactError, inventory::InventoryError, metrics::MetricsError, options::CliError,
    report::ReportError,
};

/// 失败原因逐项保留，公开文本由每个具体投影的 Display 控制。
#[derive(Debug)]
pub struct Failures<T>(Vec<T>);

impl<T> Failures<T> {
    /// `None` 表示没有失败项，空集合不需要生成失败报告。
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
        use base64::{Engine, engine::general_purpose::STANDARD};
        // 外部原文可能包含无效 UTF-8 和私有路径。逐字节留给加密附件，不放入 Display。
        if !bytes.is_empty() {
            private_diagnostic!("stderr.base64={}", STANDARD.encode(&bytes));
        }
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

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum NixExecError {
    #[error2(display("Nix CLI process execution failed: {source}"))]
    Process {
        source: io::Error,
        backtrace: Backtrace,
    },

    #[error2(display("Nix command '{command}' exited with failure status {status}"))]
    ExitFailure {
        command: NixCommand,
        status: ExitStatus,
        stderr: CommandStderr,
        backtrace: Backtrace,
    },

    #[error2(display("{source}"))]
    Path { source: TypeError },
    #[error2(display("路径 {path} 缺少有效的 NAR 散列"))]
    InvalidHash {
        path: StorePath,
        backtrace: Backtrace,
    },
    #[error2(display("路径 {path} 缺少有效的 NAR 大小"))]
    MissingSize {
        path: StorePath,
        backtrace: Backtrace,
    },
    #[error2(display("路径 {path} 未返回元数据"))]
    MissingMetadata {
        path: StorePath,
        backtrace: Backtrace,
    },
    #[error2(display("路径映射键 {key} 与记录中的路径 {path} 冲突"))]
    ConflictingPath {
        key: Box<StorePath>,
        path: Box<StorePath>,
        backtrace: Backtrace,
    },
    #[error2(display("路径信息列表的第 {value} 条记录缺少路径"))]
    MissingPath { value: usize, backtrace: Backtrace },
    #[error2(display("同一路径的元数据不一致 {path}"))]
    ConflictingMetadata {
        path: StorePath,
        backtrace: Backtrace,
    },
    #[error2(display("无法读取 nix store dump-path 的标准输出"))]
    MissingDumpStdout { backtrace: Backtrace },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum CompressionError {
    #[error2(display("导出 NAR 的字节数溢出"))]
    LengthOverflow { backtrace: Backtrace },
    #[error2(display("Zstd compression stream failure: {source}"))]
    Zstd {
        source: io::Error,
        backtrace: Backtrace,
    },
}

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum BuilderError {
    #[error2(display("签名密钥的 Base64 编码无效"))]
    Signing {
        source: base64::DecodeError,
        backtrace: Backtrace,
    },
    #[error2(display("读取 GHCR 凭据失败"))]
    Credentials { source: CredentialError },
    #[error2(display("{source}"))]
    Production { source: ProductionError },
    #[error2(display("{source}"))]
    Receipt { source: ReceiptError },
    #[error2(display("{source}"))]
    Retention { source: RetentionError },
    #[error2(display("{source}"))]
    Initialization { source: InitializationError },
    #[error2(display("{source}"))]
    Rebuild { source: RebuildError },
    #[error2(display("{source}"))]
    Archive { source: ArchiveError },
    #[error2(display("{source}"))]
    Verification { source: VerificationError },
    #[error2(display("{source}"))]
    Export { source: ExportError },

    #[error2(display("{source}"))]
    Artifact { source: ArtifactError },
    #[error2(display("{source}"))]
    Inventory { source: InventoryError },
    #[error2(display("{source}"))]
    Report { source: ReportError },
    #[error2(display("{source}"))]
    Metrics { source: MetricsError },
    #[error2(display("{source}"))]
    Flake {
        source: FlakeErrors,
        backtrace: Backtrace,
    },

    #[error2(display("{source}"))]
    Nix { source: NixExecError },

    #[error2(display("{source}"))]
    Compression { source: CompressionError },

    #[error2(display("{source}"))]
    Core { source: CoreError },

    #[error2(display("{source}"))]
    Oci { source: OciError },

    #[error2(display("{source}"))]
    Cli { source: CliError },

    #[error2(display(
        "GHCR 缓存包 {repo}/nix-cache 当前为 public（公开），要求 private（私有）。请用 playwright-cli 在 Package settings 核对原名包。若允许切换，请设为 Private 后重新运行 nixcache init。无法切换或核实时请停止，不要改用其他包名。"
    ))]
    InitPackagePublic {
        repo: Repository,
        backtrace: Backtrace,
    },

    #[error2(display(
        "GHCR 缓存包 {repo}/nix-cache 当前为 internal（企业内部可见），初始化要求 private（私有）。请让管理员在 Package settings 将可见性设为 Private，确认 Actions 访问权限后重新运行 nixcache init。"
    ))]
    InitPackageInternal {
        repo: Repository,
        backtrace: Backtrace,
    },

    #[error2(display(
        "无法确认 GHCR 缓存包 {repo}/nix-cache 的可见性。请核对目标仓库名、令牌的包读取权限和 Actions 访问权限。若刚建包，请稍后重新运行 nixcache init。"
    ))]
    InitVisibilityUnavailable {
        repo: Repository,
        backtrace: Backtrace,
    },

    #[error2(display("I/O error during builder execution: {source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },

    #[error2(display("Task join error: {source}"))]
    Join {
        source: tokio::task::JoinError,
        backtrace: Backtrace,
    },

    #[error2(display("{source}"))]
    Json { source: JsonError },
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
        let failure = nix_exec_error::ExitFailure2 {
            command: NixCommand::PathInfo,
            status: ExitStatus::from_raw(256),
            stderr,
        }
        .build();
        for text in [failure.to_string(), format!("{failure:?}")] {
            assert!(!text.contains("credential-example"));
        }
    }
}
