use std::{io, net::AddrParseError};

use nixcache_ghcr::OciError;
use thiserror::Error;

use crate::options::CliError;

#[derive(Clone, Copy, Error, Debug)]
pub enum ProxyIndexError {
    #[error("路径已隔离")]
    Isolated,
    #[error("缓存索引校验失败，拒绝继续")]
    Integrity,

    #[error("GHCR 只读权限不可用，请核对初始化标记、网络和 read:packages 授权")]
    Archive,

    #[error("缓存服务不可用")]
    Unavailable,
}

impl ProxyIndexError {
    pub(super) fn variant(self) -> &'static str {
        match self {
            Self::Isolated => "ProxyIndexError::Isolated",
            Self::Integrity => "ProxyIndexError::Integrity",
            Self::Archive => "ProxyIndexError::Archive",
            Self::Unavailable => "ProxyIndexError::Unavailable",
        }
    }

    // 只把错误类别交给个人客户端，不回显含签名地址的底层错误。
    pub(super) fn from_read(error: &OciError) -> Self {
        match error {
            OciError::DigestMismatch { .. }
            | OciError::HeaderDigestMismatch { .. }
            | OciError::InvalidDescriptor { .. }
            | OciError::SizeMismatch { .. }
            | OciError::SizeLimitExceeded { .. }
            | OciError::InvalidUtf8Manifest(_)
            | OciError::Compression(_)
            | OciError::UnsupportedMediaType(_)
            | OciError::Core(_)
            | OciError::Json(_) => Self::Integrity,
            _ => Self::Unavailable,
        }
    }
}

#[derive(Error, Debug)]
pub enum ProxyError {
    #[error("无法登记本轮构建目标或处理本地构建通知")]
    BuildSession,

    #[error("注销未完成，请重试 auth logout。{0}")]
    Logout(String),

    #[error("{0}")]
    Personal(&'static str),

    #[error(transparent)]
    Index(#[from] ProxyIndexError),

    #[error(transparent)]
    Cli(#[from] CliError),

    #[error(transparent)]
    Oci(#[from] OciError),

    #[error("Failed to initialize upstream cache client: {0}")]
    Upstream(#[from] reqwest::Error),

    #[error("TCP socket bind error: {0}")]
    Bind(#[from] io::Error),

    #[error("Socket address resolution error: {0}")]
    AddrParse(#[from] AddrParseError),

    #[error("Axum HTTP server execution error: {0}")]
    Server(#[source] io::Error),
}
