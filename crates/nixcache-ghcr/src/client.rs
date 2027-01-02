use error2::prelude::*;
use nixcache_core::RegistryHost;

use crate::error::oci_error;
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

use std::{path::PathBuf, sync::Arc, time::Duration};

pub use blob::BlobClient;
pub use deletion::{DeletionClient, DeletionConfirmation, PackageDeletionPreview};
pub use index::{INDEX_TAG, IndexClient, PreparedIndex};
pub use manifest::{FetchedOciArtifact, ManifestClient, RawManifest, SCHEDULING, TagList};
use nixcache_core::Repository;
pub use operation::{ReadOperation, RequestOperation, WriteOperation};
pub use path::{PATH_PREFIX, PathCandidate, PathClient, VerifiedManifest, VerifiedPath};
pub use request::{ReadFailure, ReadRetry};
pub use retention::{RetentionClient, UploadedLedger};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
pub use upload::ArchiveUpload;

use crate::{
    MetadataCacheStats, ReqwestTransport,
    auth::RegistryCredentials,
    backend::{GHCR_HOST, GitHubPackagesClient, RegistryEndpoint},
    error::OciError,
    limits::OciReadLimits,
    token::TokenManager,
    transport::OciTransport,
};

/// 每个客户端独立选择运行来源、计量和缓存。默认只启用有界读取。
#[derive(Clone, Debug, Default)]
pub struct GhcrConfig {
    /// 工作流所在的 GitHub 仓库，仅用于清单来源注解。缓存目标另行指定。
    pub source_repository: Option<Repository>,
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
    source_repository: Option<Repository>,
    token_manager: TokenManager,
    transport: T,
    limits: OciReadLimits,
    buffered_read_semaphore: Arc<Semaphore>,
    read_retry: Option<Arc<dyn Fn(ReadRetry) + Send + Sync>>,
}

impl OciClient<ReqwestTransport> {
    /// 盘点和个人代理可自定义传输策略，同时沿用统一的来源核对和计量配置。
    pub fn read_with_reqwest(
        registry: &str,
        repo: &Repository,
        credentials: RegistryCredentials,
        transport: ReqwestTransport,
        config: GhcrConfig,
    ) -> Result<Self, OciError> {
        Self::with_reqwest_transport(registry, repo, credentials, false, transport, config).attach()
    }

    /// `None` 表示传输未启用请求预算，不需要扣减剩余次数。
    pub fn remaining_requests(&self) -> Option<usize> {
        self.transport.remaining_requests()
    }

    pub(crate) fn with_reqwest_transport(
        registry: &str,
        repo: &Repository,
        credentials: RegistryCredentials,
        write_access: bool,
        transport: ReqwestTransport,
        config: GhcrConfig,
    ) -> Result<Self, OciError> {
        let mut client = Self::with_transport(
            registry,
            repo,
            credentials,
            write_access,
            transport,
            config.limits.clone(),
        )
        .attach()?;
        client.transport.configure(&config, write_access);
        client.source_repository = config.source_repository;
        Ok(client)
    }
}

impl<T: OciTransport + Clone> OciClient<T> {
    pub fn read_with_transport(
        registry: &str,
        repo: &Repository,
        credentials: RegistryCredentials,
        transport: T,
        limits: OciReadLimits,
    ) -> Result<Self, OciError> {
        Self::with_transport(registry, repo, credentials, false, transport, limits).attach()
    }

    pub(crate) fn with_transport(
        registry: &str,
        repo: &Repository,
        credentials: RegistryCredentials,
        write_access: bool,
        transport: T,
        limits: OciReadLimits,
    ) -> Result<Self, OciError> {
        let endpoint = RegistryEndpoint::parse(registry).context(oci_error::InvalidEndpoint2)?;
        let token_manager = TokenManager::new(&endpoint, repo, credentials, write_access);

        Ok(Self {
            endpoint,
            source_repository: None,
            token_manager,
            transport,
            read_retry: None,
            buffered_read_semaphore: Arc::new(Semaphore::new(limits.max_parallel_reads())),
            limits,
        })
    }

    /// 本地测试的 OCI 请求不能连到真实的 GitHub Packages。
    pub fn github(&self) -> Result<GitHubPackagesClient<T>, OciError> {
        #[cfg(feature = "test-ghcr")]
        if let Some(text) = self.authority().strip_prefix("127.0.0.1:")
            && let Ok(port) = text.parse::<u16>()
        {
            return Ok(GitHubPackagesClient::new(
                self.transport.clone(),
                self.token_manager.credentials(),
                self.repo(),
            )
            .attach()?
            .loopback(port));
        }
        if self.authority().as_str() != GHCR_HOST {
            return oci_error::InvalidRegistry2.fail();
        }
        GitHubPackagesClient::new(
            self.transport.clone(),
            self.token_manager.credentials(),
            self.repo(),
        )
        .attach()
    }

    // 读写流程共用传输连接和限额，令牌交换及缓存完全分开。
    pub(crate) fn read_only(&self) -> Self {
        let mut view = self.clone();
        view.token_manager = TokenManager::new(
            &self.endpoint,
            self.repo(),
            self.token_manager.credentials().clone(),
            false,
        );
        view
    }

    pub fn endpoint(&self) -> &RegistryEndpoint {
        &self.endpoint
    }

    pub fn authority(&self) -> &RegistryHost {
        self.endpoint.authority()
    }

    pub fn repo(&self) -> &Repository {
        self.token_manager.repo()
    }

    /// `None` 表示传输未提供缓存统计，不应把未启用记作零命中。
    pub fn metadata_cache_stats(&self) -> Option<MetadataCacheStats> {
        self.transport.metadata_cache_stats()
    }

    pub async fn retry_after(&self, delay: Duration) {
        self.transport.retry_after(delay).await;
    }

    pub async fn sleep(&self, delay: Duration) {
        self.transport.sleep(delay).await;
    }

    pub(crate) fn transport(&self) -> &T {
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
