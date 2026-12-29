mod blob;
mod deletion;
mod endpoint;
mod index;
mod manifest;
mod metadata;
mod operation;
mod path;
mod request;
mod retention;
mod upload;

use std::{convert::TryFrom, path::PathBuf, sync::Arc};

pub use blob::BlobClient;
pub use deletion::{DeletionClient, DeletionConfirmation, PackageDeletionPreview};
pub use index::IndexClient;
pub use manifest::{FetchedOciArtifact, ManifestClient, SCHEDULING, TagList};
pub use operation::{ReadOperation, RequestOperation, WriteOperation};
pub use path::{PATH_PREFIX, PathCandidate, PathClient};
pub use request::{ReadFailure, ReadRetry};
pub use retention::RetentionClient;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    ReqwestTransport,
    auth::RegistryCredentials,
    backend::{GHCR_HOST, GitHubPackagesClient, RegistryEndpoint, canonical_repository},
    error::OciError,
    limits::OciReadLimits,
    token::TokenManager,
    transport::OciTransport,
};

/// 每个客户端独立选择运行来源、计量和缓存。默认只启用有界读取。
#[derive(Clone, Debug, Default)]
pub struct GhcrConfig {
    /// 工作流所在的 GitHub 仓库，仅用于清单来源注解。缓存目标另行指定。
    pub source_repository: Option<String>,
    /// 仅写入客户端可以记录实际上传量。
    pub upload_journal: Option<PathBuf>,
    /// 仅在日志会加密保存时启用，允许记录请求体内容摘要。
    pub private_metrics: bool,
    /// 远端请求和等待事件的本地 JSONL 文件。
    pub operations: Option<PathBuf>,
    /// 按内容摘要校验后复用的本地元数据目录。
    pub metadata_cache_dir: Option<PathBuf>,
    pub limits: OciReadLimits,
}

/// Shared OCI registry context. Domain operations are exposed through the borrowed clients.
#[derive(Clone)]
pub struct OciClient<T: OciTransport> {
    endpoint: RegistryEndpoint,
    source_repository: Option<Arc<str>>,
    token_manager: TokenManager,
    transport: T,
    limits: OciReadLimits,
    buffered_read_semaphore: Arc<Semaphore>,
    read_retry: Option<Arc<dyn Fn(ReadRetry) + Send + Sync>>,
}

impl OciClient<ReqwestTransport> {
    /// 盘点和个人代理可自定义传输策略，同时沿用统一的来源核对和计量配置。
    pub fn with_reqwest_transport(
        registry: &str,
        repo: &str,
        credentials: RegistryCredentials,
        write_access: bool,
        transport: ReqwestTransport,
        config: GhcrConfig,
    ) -> Result<Self, OciError> {
        let source_repository = config
            .source_repository
            .as_deref()
            .map(canonical_repository)
            .transpose()?;
        let mut client = Self::with_transport(
            registry,
            repo,
            credentials,
            write_access,
            transport,
            config.limits.clone(),
        )?;
        client.transport.configure(&config, write_access);
        client.source_repository = source_repository.map(Arc::from);
        Ok(client)
    }
}

impl<T: OciTransport + Clone> OciClient<T> {
    pub fn with_transport(
        registry: &str,
        repo: &str,
        credentials: RegistryCredentials,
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
            source_repository: None,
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
                self.token_manager.credentials(),
                self.repo(),
            )?
            .loopback(port));
        }
        if self.authority() != GHCR_HOST {
            return Err(OciError::InvalidRegistry);
        }
        GitHubPackagesClient::new(
            self.transport.clone(),
            self.token_manager.credentials(),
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
