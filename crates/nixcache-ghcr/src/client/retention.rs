use std::collections::BTreeMap;

use error2::prelude::*;
use nixcache_core::{Repository, UploadLedger, timestamp::precise_offset};
use time::UtcDateTime;

use super::{OciClient, index::index_layers, manifest::ManifestUpload};
use crate::{
    ContentDigest, DescriptorMediaType as Media, OciTag, ZstdCodec,
    codec::decode_metadata,
    error::{OciError, descriptor_error, oci_error},
    manifest::{
        EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE, OciArtifactManifest, OciDescriptor,
        OciImageManifest,
    },
    transport::OciTransport,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ManagedKind {
    Index,
    Path,
    PermissionCheck,
    Initialized,
    Paused,
    Complete,
}

impl ManagedKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Index => "global-index-v10",
            Self::Path => "path-v1",
            Self::PermissionCheck => "permission-check-v1",
            Self::Initialized => "initialized",
            Self::Paused => "rebuild-paused",
            Self::Complete => "rebuild-complete",
        }
    }
}
pub const MANAGED_KIND: &str = "org.nixos.nixcache.managed";
const CHECK_TAG: OciTag = OciTag::literal("nixcache-retention-permission-check");

/// 只由本包已核对并上传的账本产生，不能用其他媒体类型的描述符替代。
#[must_use]
#[derive(Debug)]
pub struct UploadedLedger {
    layer: OciDescriptor,
    repo: Repository,
    authority: String,
}

impl UploadedLedger {
    pub fn descriptor(&self) -> &OciDescriptor {
        &self.layer
    }

    pub(super) fn for_client<T: OciTransport + Clone>(
        &self,
        client: &OciClient<T>,
    ) -> Result<OciDescriptor, OciError> {
        if &self.repo != client.repo() || self.authority != client.authority() {
            return Err(descriptor_error::ForeignLedger2
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        Ok(self.layer.clone())
    }
}

pub struct RetentionClient<'a, T: OciTransport> {
    client: &'a OciClient<T>,
}

impl<'a, T: OciTransport + Clone> RetentionClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    async fn probe(&self) -> Result<Option<ContentDigest>, OciError> {
        let Some(artifact) = self
            .client
            .manifests()
            .fetch_artifact(&CHECK_TAG)
            .await
            .attach()?
        else {
            return Ok(None);
        };
        let (manifest, digest) = artifact.into_parts();
        let OciArtifactManifest::Manifest(image) = manifest else {
            return Err(descriptor_error::ExpectedManifest2
                .build()
                .context(oci_error::InvalidDescriptor2));
        };
        let layer = probe_layer(&image).attach()?;
        if layer.digest.as_str() != EMPTY_CONFIG_DIGEST {
            return Err(descriptor_error::ProbeData2
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        Ok(Some(digest))
    }

    pub async fn read_ledger(
        &self,
        index: &OciImageManifest,
    ) -> Result<Option<UploadLedger>, OciError> {
        let Some(layer) = index.layers().get(1) else {
            return Ok(None);
        };
        if layer.media_type != Media::Ledger {
            return Err(descriptor_error::LedgerType2
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        let layer = index_layers(index)
            .context(oci_error::InvalidDescriptor2)?
            .ledger;
        let bytes = self
            .client
            .blobs()
            .get_metadata_descriptor(layer)
            .await
            .attach()?;
        let raw = ZstdCodec::decompress_limited(
            &bytes,
            self.client.limits().max_index_uncompressed_bytes(),
        )
        .context(oci_error::Compression2)?;
        let ledger: UploadLedger = decode_metadata(&raw).attach()?;
        ledger.validate().context(oci_error::Core2)?;
        if &ledger.repo != self.client.repo() || ledger.registry != self.client.authority() {
            return Err(descriptor_error::ForeignLedger2
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        Ok(Some(ledger))
    }

    pub(crate) async fn write_ledger(
        &self,
        ledger: &UploadLedger,
    ) -> Result<UploadedLedger, OciError> {
        ledger.validate().context(oci_error::Core2)?;
        if &ledger.repo != self.client.repo() || ledger.registry != self.client.authority() {
            return Err(descriptor_error::ForeignLedger2
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        let (digest, size, _) = self
            .client
            .blobs()
            .push_zstd_metadata(ledger)
            .await
            .attach()?;
        Ok(UploadedLedger {
            repo: self.client.repo().to_owned(),
            authority: self.client.authority().to_owned(),
            layer: OciDescriptor {
                media_type: Media::Ledger,
                digest,
                size,
                platform: None,
                annotations: None,
            },
        })
    }

    /// 只创建并删除固定的权限探测产物，不引用任何缓存 NAR。
    pub(crate) async fn check_delete_permission(&self) -> Result<(), OciError> {
        let digest = if let Some(digest) = self.probe().await.attach()? {
            digest
        } else {
            let mut candidate = artifact_manifest(
                ManagedKind::PermissionCheck,
                Media::Config,
                ContentDigest::from_bytes(b"{}"),
                EMPTY_CONFIG_SIZE,
            );
            self.client.annotate_run(&mut candidate, UtcDateTime::now());
            let upload = ManifestUpload::canonical(candidate).attach()?;
            self.client.blobs().ensure_empty_config().await.attach()?;
            // 已存在的同名标签只能在核对实际清单之后使用，竞态下不覆盖。
            if !self
                .client
                .manifests()
                .create(&CHECK_TAG, &upload)
                .await
                .attach()?
            {
                return Err(descriptor_error::ForeignProbe2
                    .build()
                    .context(oci_error::InvalidDescriptor2));
            }
            upload.raw().digest().clone()
        };
        let api = self.client.github().attach()?;
        let id = api
            .probe_id(&digest, &CHECK_TAG)
            .await
            .attach()?
            .context(descriptor_error::ProbeUnverified2)
            .context(oci_error::InvalidDescriptor2)?;
        api.delete_probe(id).await.attach()?;
        let manifests = self.client.manifests();
        let tag = CHECK_TAG;
        let (listed, visible) = tokio::join!(
            api.probe_remains(id, &digest, &tag),
            manifests.exists_remote(&digest),
        );
        let listed = listed.attach()?;
        let visible = visible.attach()?;
        if listed || visible {
            return Err(descriptor_error::ProbeRemains2
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        Ok(())
    }
}

fn probe_layer(manifest: &OciImageManifest) -> Result<&OciDescriptor, OciError> {
    let [layer] = manifest.layers() else {
        return Err(descriptor_error::ForeignProbe2
            .build()
            .context(oci_error::InvalidDescriptor2));
    };
    if manifest.config().media_type != Media::Config
        || manifest.config().size != EMPTY_CONFIG_SIZE
        || layer.media_type != Media::Config
        || layer.size != EMPTY_CONFIG_SIZE
        || manifest.config().digest.as_str() != EMPTY_CONFIG_DIGEST
        || manifest
            .annotations()
            .and_then(|values| values.get(MANAGED_KIND))
            .map(String::as_str)
            != Some(ManagedKind::PermissionCheck.as_str())
    {
        return Err(descriptor_error::ForeignProbe2
            .build()
            .context(oci_error::InvalidDescriptor2));
    }
    Ok(layer)
}

impl<T: OciTransport> OciClient<T> {
    /// 仅索引和权限探测记录本次运行。固定空标记和路径清单不能携带来源和时间。
    pub(super) fn annotate_run(&self, manifest: &mut OciImageManifest, now: UtcDateTime) {
        manifest.annotate("org.opencontainers.image.created", precise_offset(now));
        if let Some(repository) = &self.source_repository {
            manifest.annotate(
                "org.opencontainers.image.source",
                format!("https://github.com/{repository}"),
            );
        }
    }
}

pub(super) fn artifact_manifest(
    kind: ManagedKind,
    media_type: Media,
    digest: ContentDigest,
    size: u64,
) -> OciImageManifest {
    OciImageManifest::managed(
        vec![OciDescriptor {
            media_type,
            digest,
            size,
            platform: None,
            annotations: None,
        }],
        BTreeMap::from([(MANAGED_KIND.into(), kind.as_str().into())]),
    )
}
