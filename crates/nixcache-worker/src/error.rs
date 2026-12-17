use nixcache_core::{CoreError, TypeError};
use nixcache_ghcr::OciError;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Error, Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub enum WorkerStoreError {
    #[error("Worker Fetch/Network error: {0}")]
    Fetch(String),

    #[error("Worker HTTP Header parse/set error: {0}")]
    Header(String),

    #[error("OCI registry operation error: {0}")]
    Oci(String),

    #[error("Core format / hash error: {0}")]
    Core(String),

    #[error("Aggregated refresh failed for components: {errors:?}")]
    AggregatedRefreshFailed { errors: Vec<String> },
}

impl From<TypeError> for WorkerStoreError {
    fn from(err: TypeError) -> Self {
        Self::Core(err.to_string())
    }
}

impl From<CoreError> for WorkerStoreError {
    fn from(err: CoreError) -> Self {
        Self::Core(err.to_string())
    }
}

impl From<OciError> for WorkerStoreError {
    fn from(err: OciError) -> Self {
        Self::Oci(err.to_string())
    }
}

impl From<worker::Error> for WorkerStoreError {
    fn from(err: worker::Error) -> Self {
        let msg = err.to_string();
        if msg.contains("Header") {
            Self::Header(msg)
        } else {
            Self::Fetch(msg)
        }
    }
}

impl From<WorkerStoreError> for worker::Error {
    fn from(err: WorkerStoreError) -> Self {
        worker::Error::RustError(err.to_string())
    }
}
