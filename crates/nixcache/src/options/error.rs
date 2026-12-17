use std::{io, net::AddrParseError};

use nixcache_core::TypeError;
use nixcache_ghcr::OciError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum CliError {
    #[cfg(feature = "test-ghcr")]
    #[error("Test binaries require NIXCACHE_TEST_GHCR_PORT in 1..=65535")]
    MissingTestPort,

    #[error("{0} has been removed, unset it before running this command")]
    RemovedSetting(&'static str),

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
