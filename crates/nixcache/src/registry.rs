//! 唯一能为实际命令建立写连接的适配层。业务代码只能提交自己已核实的变更。
use std::ops::Deref;

use error2::prelude::*;
use nixcache_core::{
    CacheIndexRoot, IndexEntry, PublicKey, Repository, ShardBlobDigest, ShardDataPayload,
    UploadLedger, metadata::PrivateArchive,
};
use nixcache_ghcr::{
    BlobTransfer, ContentDigest, DeletionConfirmation, GhcrConfig, OciClient as Reader, OciError,
    PreparedIndex, RegistryCredentials, ReqwestTransport, UploadedLedger,
    client::ReadRetry,
    roles::{
        CheckPermissions, DeletePackage, Gc, Init, Metadata, OciClient, Rebuild, Repair, Replace,
        Role, Upload,
    },
};
use time::UtcDateTime;

use crate::{
    BuilderError,
    command::Ticket,
    error::builder_error,
    init::EmptyIndex,
    nix::{
        exporter::{LocalArchive, LocalPath},
        signing::PathSigner,
    },
    production::CheckedIndex,
    rebuild::{ProbePassed, RebuiltIndex},
    receipt::has_private_signature,
    retention::Reclaimable,
    snapshot::archives::verify_body,
    validation::receipt_error,
};

struct Permit;
pub(crate) struct Access<R: Role>(OciClient<R, Permit>);

impl<R: Role> Access<R> {
    pub(crate) fn open(
        _ticket: Ticket<R>,
        registry: &str,
        repo: &Repository,
        credentials: RegistryCredentials,
        config: GhcrConfig,
    ) -> Result<Self, OciError> {
        OciClient::connect(&Permit, registry, repo, credentials, config)
            .attach()
            .map(Self)
    }
}

impl<R: Role> Deref for Access<R> {
    type Target = Reader<ReqwestTransport>;

    fn deref(&self) -> &Self::Target {
        self.0.read_only()
    }
}

impl Access<Upload> {
    pub(crate) fn observed(
        &self,
        observe: impl Fn(ReadRetry) + Send + Sync + Clone + 'static,
    ) -> Self {
        Self(self.0.observed(observe))
    }

    pub(crate) async fn upload(
        &self,
        local: LocalArchive,
        transfer: BlobTransfer,
    ) -> Result<ContentDigest, OciError> {
        self.0
            .upload(Permit, local.into_upload(), transfer)
            .await
            .attach()
    }

    pub(crate) async fn verify_local(
        &self,
        path: LocalPath,
    ) -> Result<VerifiedBody<'_, Upload>, BuilderError> {
        VerifiedBody::read(self, path.entry()).await.attach()
    }
}

impl Access<Repair> {
    pub(crate) async fn verify_existing(
        &self,
        entry: &IndexEntry,
    ) -> Result<VerifiedBody<'_, Repair>, BuilderError> {
        VerifiedBody::read(self, entry.clone()).await.attach()
    }
}

/// 完整回读绑定路径、目标和操作角色。签发和恢复均消耗核实结果。
#[must_use]
pub(crate) struct VerifiedBody<'a, R: Role> {
    writer: &'a Access<R>,
    entry: IndexEntry,
    bytes: u64,
}

impl<'a, R: Role> VerifiedBody<'a, R> {
    async fn read(writer: &'a Access<R>, entry: IndexEntry) -> Result<Self, BuilderError> {
        let path = PrivateArchive::from_entry(&entry)
            .context(receipt_error::Compression2)
            .context(builder_error::Receipt2)?;
        let bytes = verify_body(writer, path).await.attach()?;
        Ok(Self {
            writer,
            entry,
            bytes,
        })
    }
}

impl VerifiedBody<'_, Upload> {
    pub(crate) async fn publish_path(self, signer: &PathSigner) -> Result<IndexEntry, OciError> {
        let mut entry = self.entry;
        use nixcache_ghcr::error::oci_error;
        let key = signer.public_key();
        let expected = entry.fingerprint();
        if !has_private_signature(key, &expected, &entry.narinfo_meta.signatures) {
            entry
                .add_signature(signer.sign(&expected))
                .context(oci_error::Core2)?;
        }
        self.writer
            .0
            .publish_path(Permit, &mut entry, key, |message| signer.sign(message))
            .await
            .attach()?;
        Ok(entry)
    }
}

impl VerifiedBody<'_, Repair> {
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    pub(crate) async fn restore_path(self, key: &PublicKey) -> Result<bool, OciError> {
        self.writer
            .0
            .restore_path(Permit, &self.entry, key)
            .await
            .attach()
    }
}

impl<R: Metadata> Access<R> {
    pub(crate) async fn ledger(&self, ledger: &UploadLedger) -> Result<UploadedLedger, OciError> {
        self.0.stage_ledger(Permit, ledger).await.attach()
    }

    pub(crate) async fn root(
        &self,
        root: &CacheIndexRoot,
        ledger: &UploadedLedger,
        now: UtcDateTime,
    ) -> Result<PreparedIndex, OciError> {
        self.0.stage_root(Permit, root, ledger, now).await.attach()
    }

    pub(crate) async fn shard(
        &self,
        shard: &ShardDataPayload,
    ) -> Result<(ShardBlobDigest, u64, u64), OciError> {
        self.0.stage_shard(Permit, shard).await.attach()
    }
}

impl<R: Replace> Access<R> {
    pub(crate) fn reuse_shards(
        &self,
        manifest: &PreparedIndex,
        ledger: &UploadedLedger,
        now: UtcDateTime,
    ) -> Result<PreparedIndex, OciError> {
        self.0.reuse_shards(Permit, manifest, ledger, now).attach()
    }

    pub(crate) async fn commit(&self, change: CheckedIndex<'_, R>) -> Result<(), OciError> {
        self.0.replace(Permit, change.index()).await.attach()
    }
}

impl Access<Init> {
    pub(crate) async fn marker(&self) -> Result<(), OciError> {
        self.0.initialize(Permit).await.attach()
    }

    pub(crate) async fn initialize(&self, empty: EmptyIndex) -> Result<bool, OciError> {
        self.0.create_index(Permit, empty.index()).await.attach()
    }
}

impl Access<Gc> {
    pub(crate) async fn reclaim(&self, version: Reclaimable<'_>) -> Result<bool, OciError> {
        self.0.reclaim(Permit, version.version()).await.attach()
    }
}

impl Access<Rebuild> {
    pub(crate) async fn pause(&self) -> Result<(), OciError> {
        self.0.pause(Permit).await.attach()
    }

    pub(crate) async fn rebuild(&self, checked: RebuiltIndex<'_>) -> Result<bool, OciError> {
        let (index, existing) = checked.parts();
        if existing {
            self.0.replace(Permit, index).await.attach().map(|()| true)
        } else {
            self.0.create_index(Permit, index).await.attach()
        }
    }
}

impl ProbePassed<'_> {
    pub(crate) async fn resume(self) -> Result<(), OciError> {
        self.writer().0.resume(Permit).await.attach()
    }
}

impl Access<CheckPermissions> {
    pub(crate) async fn probe(self) -> Result<(), OciError> {
        self.0.probe(Permit).await.attach()
    }
}

impl Access<DeletePackage> {
    pub(crate) async fn delete_package(
        self,
        confirmation: DeletionConfirmation,
    ) -> Result<bool, OciError> {
        self.0.delete(Permit, confirmation).await.attach()
    }
}
