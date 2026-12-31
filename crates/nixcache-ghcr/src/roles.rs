//! 角色限制可用的网络操作。命令入口选择授权类型，业务层持有对应的非公开构造权。
//! 只读视图独立交换令牌。任何子客户端都不能从这个视图恢复写入通道。
use std::{marker::PhantomData, ops::Deref};

use error2::prelude::*;
use nixcache_core::{
    CacheIndexRoot, IndexEntry, NixSignature, PublicKey, Repository, ShardBlobDigest,
    ShardDataPayload, UploadLedger,
};
use time::UtcDateTime;

use crate::{
    BlobTransfer, ContentDigest, DeletionConfirmation, GhcrConfig, GitHubPackageVersion,
    OciClient as Reader, OciError, OciImageManifest, PreparedIndex, RegistryCredentials,
    ReqwestTransport, UploadedLedger,
    client::{ArchiveUpload, ReadRetry},
    create_tokio_reqwest_client,
};

mod sealed {
    pub trait Role {}
}

pub trait Role: sealed::Role + Copy {}
macro_rules! roles {
    ($($r:ident),+) => {$(
        #[derive(Clone, Copy)]
        pub enum $r {}
        impl sealed::Role for $r {}
        impl Role for $r {}
    )+};
}
roles!(
    Upload,
    Publish,
    Gc,
    Repair,
    Rebuild,
    Init,
    CheckPermissions,
    DeletePackage
);

pub type ReadOnly = Reader<ReqwestTransport>;

pub trait Metadata: Role {}
impl Metadata for Init {}
impl Metadata for Publish {}
impl Metadata for Gc {}
impl Metadata for Repair {}
impl Metadata for Rebuild {}

pub trait Replace: Metadata {}
impl Replace for Publish {}
impl Replace for Gc {}
impl Replace for Repair {}
impl Replace for Rebuild {}

pub trait Create: Metadata {}
impl Create for Init {}
impl Create for Rebuild {}

/// K 由命令入口提供。写操作须持有相同类型的授权，不能从客户端提取。
pub struct OciClient<R: Role, K> {
    read: ReadOnly,
    write: Reader<ReqwestTransport>,
    role: PhantomData<(R, K)>,
}

impl<R: Role, K> Deref for OciClient<R, K> {
    type Target = ReadOnly;

    fn deref(&self) -> &Self::Target {
        &self.read
    }
}

impl<R: Role, K> OciClient<R, K> {
    pub fn connect(
        _: &K,
        registry: &str,
        repo: &Repository,
        credentials: RegistryCredentials,
        config: GhcrConfig,
    ) -> Result<Self, OciError> {
        let write =
            create_tokio_reqwest_client(registry, repo, credentials, true, config).attach()?;
        let read = write.read_only();
        Ok(Self {
            read,
            write,
            role: PhantomData,
        })
    }

    pub fn read_only(&self) -> &ReadOnly {
        &self.read
    }
}

impl<K> OciClient<Upload, K> {
    pub fn observed(&self, observe: impl Fn(ReadRetry) + Send + Sync + Clone + 'static) -> Self {
        Self {
            read: self.read.observe_read_retries(observe.clone()),
            write: self.write.observe_read_retries(observe),
            role: PhantomData,
        }
    }

    pub async fn upload(
        &self,
        _: K,
        upload: ArchiveUpload,
        transfer: BlobTransfer,
    ) -> Result<ContentDigest, OciError> {
        self.write
            .blobs()
            .push_archive(upload, transfer)
            .await
            .attach()
    }

    pub async fn publish_path(
        &self,
        _: K,
        entry: &mut IndexEntry,
        key: &PublicKey,
        sign: impl FnOnce(&str) -> NixSignature,
    ) -> Result<(), OciError> {
        self.write.paths().publish(entry, key, sign).await.attach()
    }
}

impl<K> OciClient<Repair, K> {
    pub async fn restore_path(
        &self,
        _: K,
        entry: &IndexEntry,
        key: &PublicKey,
    ) -> Result<bool, OciError> {
        self.write.paths().restore(entry, key).await.attach()
    }
}

impl<R: Metadata, K> OciClient<R, K> {
    pub async fn stage_ledger(
        &self,
        _: K,
        ledger: &UploadLedger,
    ) -> Result<UploadedLedger, OciError> {
        self.write.retention().write_ledger(ledger).await.attach()
    }

    pub async fn stage_root(
        &self,
        _: K,
        root: &CacheIndexRoot,
        ledger: &UploadedLedger,
        now: UtcDateTime,
    ) -> Result<PreparedIndex, OciError> {
        self.write
            .indexes()
            .prepare(root, ledger, now)
            .await
            .attach()
    }

    pub async fn stage_shard(
        &self,
        _: K,
        shard: &ShardDataPayload,
    ) -> Result<(ShardBlobDigest, u64, u64), OciError> {
        self.write.indexes().push_shard_data(shard).await.attach()
    }
}

impl<R: Replace, K> OciClient<R, K> {
    pub fn reuse_shards(
        &self,
        _: K,
        manifest: &OciImageManifest,
        ledger: &UploadedLedger,
        now: UtcDateTime,
    ) -> Result<PreparedIndex, OciError> {
        self.write.indexes().renew(manifest, ledger, now).attach()
    }

    pub async fn replace(&self, _: K, index: &PreparedIndex) -> Result<(), OciError> {
        self.write.indexes().commit_prepared(index).await.attach()
    }
}

impl<R: Create, K> OciClient<R, K> {
    pub async fn create_index(&self, _: K, index: &PreparedIndex) -> Result<bool, OciError> {
        self.write.indexes().create(index).await.attach()
    }
}

impl<K> OciClient<Init, K> {
    pub async fn initialize(&self, _: K) -> Result<(), OciError> {
        self.write.manifests().write_initial_marker().await.attach()
    }
}

impl<K> OciClient<Gc, K> {
    pub async fn reclaim(&self, _: K, version: &GitHubPackageVersion) -> Result<bool, OciError> {
        let api = self.write.github().attach()?;
        api.private_package().await.attach()?;
        api.delete_verified_version(version).await.attach()
    }
}

impl<K> OciClient<Rebuild, K> {
    pub async fn pause(&self, _: K) -> Result<(), OciError> {
        self.write.manifests().set_paused(true).await.attach()
    }

    pub async fn resume(&self, _: K) -> Result<(), OciError> {
        self.write.manifests().set_paused(false).await.attach()
    }
}

impl<K> OciClient<CheckPermissions, K> {
    pub async fn probe(&self, _: K) -> Result<(), OciError> {
        self.write
            .retention()
            .check_delete_permission()
            .await
            .attach()
    }
}

impl<K> OciClient<DeletePackage, K> {
    pub async fn delete(self, _: K, confirmation: DeletionConfirmation) -> Result<bool, OciError> {
        self.write
            .deletion()
            .delete_entire_package(&confirmation)
            .await
            .attach()
    }
}
