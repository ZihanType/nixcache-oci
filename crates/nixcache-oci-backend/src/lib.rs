pub use nixcache_oci::{BearerChallenge, RegistryCredentials};

#[cfg(feature = "tokio-reqwest")]
#[path = "metadata-cache.rs"]
mod metadata_cache;

#[cfg(feature = "tokio-reqwest")]
#[path = "upload-journal.rs"]
mod upload_journal;

#[cfg(feature = "tokio-reqwest")]
#[path = "tokio-reqwest.rs"]
pub mod tokio_reqwest;

#[cfg(feature = "tokio-reqwest")]
pub use tokio_reqwest::{ReqwestTransport, create_tokio_reqwest_client};
