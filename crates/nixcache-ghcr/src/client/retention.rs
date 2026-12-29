use crate::error::DescriptorError;
use std::collections::BTreeMap;

use nixcache_core::{UploadLedger, timestamp::precise_offset};

use time::UtcDateTime;

use super::{OciClient, endpoint::compute_sha256_digest};
use crate::{
    ContentDigest, DescriptorMediaType as Media, ZstdCodec,
    codec::decode_metadata,
    error::OciError,
    manifest::{
        EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE, OCI_IMAGE_MANIFEST_MEDIA_TYPE, OciArtifactManifest,
        OciDescriptor, OciImageManifest,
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
const CHECK_TAG: &str = "nixcache-retention-permission-check";

pub struct RetentionClient<'a, T: OciTransport> {
    client: &'a OciClient<T>,
}

impl<'a, T: OciTransport + Clone> RetentionClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    async fn manifest(
        &self,
        reference: &str,
    ) -> Result<Option<(OciImageManifest, String)>, OciError> {
        match self.client.manifests().fetch_artifact(reference).await? {
            None => Ok(None),
            Some(artifact) => match artifact.manifest {
                OciArtifactManifest::Manifest(manifest) => Ok(Some((manifest, artifact.digest))),
                OciArtifactManifest::Index(_) => {
                    Err(invalid(reference, DescriptorError::ExpectedManifest))
                }
            },
        }
    }

    pub async fn read_ledger(
        &self,
        index: &OciImageManifest,
    ) -> Result<Option<UploadLedger>, OciError> {
        let Some(layer) = index.layers.get(1) else {
            return Ok(None);
        };
        if layer.media_type != Media::Ledger {
            return Err(invalid("ledger", DescriptorError::LedgerType));
        }
        let bytes = self.client.blobs().get_metadata_descriptor(layer).await?;
        let raw = ZstdCodec::decompress_limited(
            &bytes,
            self.client.limits().max_index_uncompressed_bytes(),
        )?;
        let ledger: UploadLedger = decode_metadata(&raw)?;
        ledger.validate()?;
        if ledger.repo != self.client.repo() || ledger.registry != self.client.authority() {
            return Err(invalid(
                layer.digest.as_str(),
                DescriptorError::ForeignLedger,
            ));
        }
        Ok(Some(ledger))
    }

    pub async fn write_ledger(&self, ledger: &UploadLedger) -> Result<OciDescriptor, OciError> {
        ledger.validate()?;
        if ledger.repo != self.client.repo() || ledger.registry != self.client.authority() {
            return Err(invalid("ledger", DescriptorError::ForeignLedger));
        }
        let (digest, size, _) = self.client.blobs().push_zstd_metadata(ledger).await?;
        Ok(OciDescriptor {
            media_type: Media::Ledger,
            digest,
            size,
            platform: None,
            annotations: None,
        })
    }

    /// 只创建并删除固定的权限探测产物，不引用任何缓存 NAR。
    pub async fn check_delete_permission(&self) -> Result<(), OciError> {
        self.client.blobs().ensure_empty_config().await?;
        let candidate = self.client.run_manifest(
            ManagedKind::PermissionCheck,
            Media::Config,
            ContentDigest::from_bytes(b"{}"),
            EMPTY_CONFIG_SIZE,
        );
        let existing = self.manifest(CHECK_TAG).await?;
        let digest = if let Some((manifest, digest)) = existing {
            validate_kind(&manifest, ManagedKind::PermissionCheck, CHECK_TAG)?;
            if manifest.layers[0].digest.as_str() != EMPTY_CONFIG_DIGEST {
                return Err(invalid(CHECK_TAG, DescriptorError::ProbeData));
            }
            digest
        } else {
            let json = candidate.canonical_json()?;
            self.client.manifests().put(CHECK_TAG, &json).await?;
            compute_sha256_digest(json.as_bytes())
        };
        let api = self.client.github()?;
        let id = api
            .probe_id(&digest, CHECK_TAG)
            .await?
            .ok_or_else(|| invalid(CHECK_TAG, DescriptorError::ProbeUnverified))?;
        api.delete_package_version(id).await?;
        if api.contains_version(id).await? {
            return Err(invalid(CHECK_TAG, DescriptorError::ProbeRemains));
        }
        Ok(())
    }
}

fn validate_kind(
    manifest: &OciImageManifest,
    kind: ManagedKind,
    target: &str,
) -> Result<(), OciError> {
    if manifest.layers.len() != 1
        || manifest.config.digest.as_str() != EMPTY_CONFIG_DIGEST
        || manifest
            .annotations
            .as_ref()
            .and_then(|values| values.get(MANAGED_KIND))
            .map(String::as_str)
            != Some(kind.as_str())
    {
        return Err(invalid(target, DescriptorError::ForeignProbe));
    }
    Ok(())
}

impl<T: OciTransport> OciClient<T> {
    /// 仅索引和权限探测记录本次运行。固定空标记和路径清单不能携带来源和时间。
    pub(super) fn run_manifest(
        &self,
        kind: ManagedKind,
        media_type: Media,
        digest: ContentDigest,
        size: u64,
    ) -> OciImageManifest {
        let mut manifest = artifact_manifest(kind, media_type, digest, size);
        let annotations = manifest.annotations.get_or_insert_default();
        annotations.insert(
            "org.opencontainers.image.created".into(),
            precise_offset(UtcDateTime::now()),
        );
        if let Some(repository) = &self.source_repository {
            annotations.insert(
                "org.opencontainers.image.source".into(),
                format!("https://github.com/{repository}"),
            );
        }
        manifest
    }
}

pub(super) fn artifact_manifest(
    kind: ManagedKind,
    media_type: Media,
    digest: ContentDigest,
    size: u64,
) -> OciImageManifest {
    OciImageManifest {
        schema_version: 2,
        media_type: OCI_IMAGE_MANIFEST_MEDIA_TYPE.into(),
        config: OciDescriptor {
            media_type: Media::Config,
            digest: ContentDigest::from_bytes(b"{}"),
            size: EMPTY_CONFIG_SIZE,
            platform: None,
            annotations: None,
        },
        layers: vec![OciDescriptor {
            media_type,
            digest,
            size,
            platform: None,
            annotations: None,
        }],
        annotations: Some(BTreeMap::from([(
            MANAGED_KIND.into(),
            kind.as_str().into(),
        )])),
    }
}

fn invalid(target: &str, details: DescriptorError) -> OciError {
    OciError::InvalidDescriptor {
        target: target.into(),
        details,
    }
}
