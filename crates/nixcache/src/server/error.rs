use std::{io, net::AddrParseError};

use nixcache_core::CoreError;
use nixcache_ghcr::OciError;
use thiserror::Error;

use crate::options::CliError;

#[derive(Error, Debug)]
pub enum ProxyIndexError {
    #[error("cache-index unavailable")]
    Unavailable,

    #[error(transparent)]
    Oci(#[from] OciError),

    #[error(transparent)]
    Core(#[from] CoreError),
}

#[derive(Error, Debug)]
pub enum ProxyError {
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
