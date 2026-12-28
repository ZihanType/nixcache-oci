mod blob;
mod deletion;
mod endpoint;
mod index;
mod manifest;
mod metadata;
mod path;
mod request;
mod retention;
mod upload;

use std::{convert::TryFrom, sync::Arc};

pub use blob::BlobClient;
pub use deletion::{DeletionClient, PackageDeletionPreview};
pub use index::IndexClient;
pub use manifest::{FetchedOciArtifact, ManifestClient, SCHEDULING, TagList};
pub use path::{PATH_PREFIX, PathCandidate, PathClient};
pub use request::{ReadFailure, ReadRetry};
pub use retention::RetentionClient;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    auth::RegistryCredentials,
    backend::{GHCR_HOST, GitHubPackagesClient, RegistryEndpoint},
    error::OciError,
    limits::OciReadLimits,
    token::TokenManager,
    transport::OciTransport,
};

/// Shared OCI registry context. Domain operations are exposed through the borrowed clients.
#[derive(Clone)]
pub struct OciClient<T: OciTransport> {
    endpoint: RegistryEndpoint,
    token_manager: TokenManager,
    transport: T,
    limits: OciReadLimits,
    buffered_read_semaphore: Arc<Semaphore>,
    read_retry: Option<Arc<dyn Fn(ReadRetry) + Send + Sync>>,
}

impl<T: OciTransport + Clone> OciClient<T> {
    pub fn with_transport(
        registry: &str,
        repo: &str,
        credentials: impl Into<RegistryCredentials>,
        write_access: bool,
        transport: T,
        limits: OciReadLimits,
    ) -> Result<Self, OciError> {
        limits
            .validate()
            .expect("OciReadLimits must be constructed through a checked constructor");
        let endpoint = RegistryEndpoint::parse(registry)?;
        let token_manager = TokenManager::new(&endpoint, repo, credentials, write_access)?;

        Ok(Self {
            endpoint,
            token_manager,
            transport,
            read_retry: None,
            buffered_read_semaphore: Arc::new(Semaphore::new(
                usize::try_from(limits.max_parallel_reads())
                    .expect("validated parallel read limit must fit usize"),
            )),
            limits,
        })
    }

    /// 本地测试的 OCI 请求不能连到真实的 GitHub Packages。
    pub fn github(&self) -> Result<GitHubPackagesClient<T>, OciError> {
        #[cfg(feature = "test-ghcr")]
        if let Some(port) = self
            .authority()
            .strip_prefix("127.0.0.1:")
            .and_then(|s| s.parse::<u16>().ok())
        {
            return Ok(GitHubPackagesClient::new(
                self.transport.clone(),
                self.token_manager.auth_token(),
                self.repo(),
            )?
            .loopback(port));
        }
        if self.authority() != GHCR_HOST {
            return Err(OciError::InvalidRegistry);
        }
        GitHubPackagesClient::new(
            self.transport.clone(),
            self.token_manager.auth_token(),
            self.repo(),
        )
    }

    pub fn endpoint(&self) -> &RegistryEndpoint {
        &self.endpoint
    }

    pub fn authority(&self) -> &str {
        self.endpoint.authority()
    }

    pub fn repo(&self) -> &str {
        self.token_manager.repo()
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn limits(&self) -> &OciReadLimits {
        &self.limits
    }

    pub(crate) async fn acquire_buffered_read(&self) -> OwnedSemaphorePermit {
        self.buffered_read_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("OCI buffered read semaphore is never closed")
    }

    pub fn paths(&self) -> PathClient<'_, T> {
        PathClient::new(self)
    }

    pub fn retention(&self) -> RetentionClient<'_, T> {
        RetentionClient::new(self)
    }

    pub fn blobs(&self) -> BlobClient<'_, T> {
        BlobClient::new(self)
    }

    pub fn manifests(&self) -> ManifestClient<'_, T> {
        ManifestClient::new(self)
    }

    pub fn indexes(&self) -> IndexClient<'_, T> {
        IndexClient::new(self)
    }

    pub fn deletion(&self) -> DeletionClient<'_, T> {
        DeletionClient::new(self)
    }
}
