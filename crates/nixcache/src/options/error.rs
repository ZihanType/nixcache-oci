use std::{io, net::AddrParseError};

use nixcache_core::TypeError;
use nixcache_ghcr::{CredentialsError, OciError};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum CliError {
    #[cfg(feature = "test-ghcr")]
    #[error("Test binaries require --test-ghcr-port in 1..=65535")]
    MissingTestPort,

    #[error("无法读取 GitHub 令牌文件 {0}")]
    TokenFile(#[source] io::Error),
    #[error("请显式指定 --github-token-file 或通过管道使用 --github-token-stdin")]
    MissingToken,
    #[error("GitHub 令牌格式无效")]
    TokenSyntax,
    #[error("GHCR 凭据无效，{0}")]
    RegistryCredentials(#[source] CredentialsError),
    #[error("缺少 --public-key")]
    MissingKey,
    #[error("--public-key 需要带名称的 Nix Ed25519 公钥")]
    InvalidKey,
    #[error("运行信息文件不能为空")]
    EmptyRunField,
    #[error("运行信息文件只能包含单行输入")]
    MultilineRunField,
    #[error("显式运行信息与当前作业不符 {0}")]
    RunMismatch(&'static str),
    #[error("--older-than 必须晚于 --newer-than 对应的时刻")]
    TimeRange,
    #[error("--min-size 不能大于 --max-size")]
    SizeRange,
    #[error("--all 与条目筛选条件不能同时使用")]
    AllConflict,
    #[error("--flake-path 和 --attributes 必须一起提供且不能为空")]
    FlakeSelection,
    #[error("筛选条件不能为空")]
    EmptySelection,

    #[error("I/O error during CLI operations: {0}")]
    Io(#[from] io::Error),

    #[error("Socket address parsing failed: {0}")]
    AddrParse(#[from] AddrParseError),

    #[error(transparent)]
    Oci(#[from] OciError),

    #[error(
        "Invalid time for {flag}: '{value}'. Expected an RFC 3339 timestamp or a non-negative duration (d, h, m, s)"
    )]
    InvalidTime { flag: &'static str, value: String },

    #[error("Invalid StoreHash '{value}': {source}")]
    InvalidStoreHash {
        value: String,
        #[source]
        source: TypeError,
    },
}
