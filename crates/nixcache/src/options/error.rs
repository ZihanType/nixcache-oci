use std::{io, net::AddrParseError};

use error2::prelude::*;
use nixcache_core::TypeError;
use nixcache_ghcr::{CredentialsError, OciError};

#[derive(Error2, Debug)]
#[error2(module, vis(pub))]
pub enum CliError {
    #[cfg(feature = "test-ghcr")]
    #[error2(display("Test binaries require --test-ghcr-port in 1..=65535"))]
    MissingTestPort { backtrace: Backtrace },

    #[error2(display("无法读取 GitHub 令牌文件 {source}"))]
    TokenFile {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("请显式指定 --github-token-file 或通过管道使用 --github-token-stdin"))]
    MissingToken { backtrace: Backtrace },
    #[error2(display("GitHub 令牌格式无效"))]
    TokenSyntax { backtrace: Backtrace },
    #[error2(display("GHCR 凭据无效，{source}"))]
    RegistryCredentials { source: CredentialsError },
    #[error2(display("缺少 --public-key"))]
    MissingKey { backtrace: Backtrace },
    #[error2(display("--public-key 需要带名称的 Nix Ed25519 公钥"))]
    InvalidKey { backtrace: Backtrace },
    #[error2(display("无效的构建信息 {source}"))]
    RunField { source: TypeError },
    #[error2(display("运行信息文件不能为空"))]
    EmptyRunField { backtrace: Backtrace },
    #[error2(display("运行信息文件只能包含单行输入"))]
    MultilineRunField { backtrace: Backtrace },
    #[error2(display("显式运行信息与当前作业不符 {value}"))]
    RunMismatch {
        value: &'static str,
        backtrace: Backtrace,
    },
    #[error2(display("--older-than 必须晚于 --newer-than 对应的时刻"))]
    TimeRange { backtrace: Backtrace },
    #[error2(display("--min-size 不能大于 --max-size"))]
    SizeRange { backtrace: Backtrace },
    #[error2(display("--all 与条目筛选条件不能同时使用"))]
    AllConflict { backtrace: Backtrace },
    #[error2(display("--flake-path 和 --attributes 必须一起提供且不能为空"))]
    FlakeSelection { backtrace: Backtrace },
    #[error2(display("筛选条件不能为空"))]
    EmptySelection { backtrace: Backtrace },

    #[error2(display("I/O error during CLI operations: {source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },

    #[error2(display("Socket address parsing failed: {source}"))]
    AddrParse {
        source: AddrParseError,
        backtrace: Backtrace,
    },

    #[error2(display("{source}"))]
    Oci { source: OciError },

    #[error2(display(
        "Invalid time for {flag}: '{value}'. Expected an RFC 3339 timestamp or a non-negative duration (d, h, m, s)"
    ))]
    InvalidTime {
        flag: &'static str,
        value: String,
        backtrace: Backtrace,
    },

    #[error2(display("Invalid StoreHash '{value}': {source}"))]
    InvalidStoreHash { value: String, source: TypeError },
}
