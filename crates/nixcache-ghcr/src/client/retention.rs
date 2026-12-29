use std::collections::{BTreeMap, HashMap};

use nixcache_core::{UploadLedger, timestamp::precise_offset};
use serde_json::{Value, to_value};
use time::UtcDateTime;

use super::{OciClient, endpoint::compute_sha256_digest};
use crate::{
    ZstdCodec,
    codec::decode_metadata,
    error::OciError,
    manifest::{
        EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE, OCI_IMAGE_CONFIG_MEDIA_TYPE,
        OCI_IMAGE_MANIFEST_MEDIA_TYPE, OciArtifactManifest, OciDescriptor, OciImageManifest,
    },
    transport::OciTransport,
};

pub(super) const INDEX_KIND: &str = "global-index-v10";
pub(super) const LEDGER_MEDIA_TYPE: &str = "application/vnd.nixcache.upload-ledger.v3+msgpack+zstd";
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
                _ => Err(invalid(reference, "expected an OCI image manifest")),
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
        if layer.media_type != LEDGER_MEDIA_TYPE {
            return Err(invalid("ledger", "unexpected ledger layer media type"));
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
                &layer.digest,
                "upload ledger belongs to another cache",
            ));
        }
        Ok(Some(ledger))
    }

    pub async fn write_ledger(&self, ledger: &UploadLedger) -> Result<OciDescriptor, OciError> {
        ledger.validate()?;
        if ledger.repo != self.client.repo() || ledger.registry != self.client.authority() {
            return Err(invalid("ledger", "upload ledger belongs to another cache"));
        }
        let (digest, size, _) = self.client.blobs().push_zstd_metadata(ledger).await?;
        Ok(OciDescriptor {
            media_type: LEDGER_MEDIA_TYPE.into(),
            digest: digest.as_str().into(),
            size,
            platform: None,
            annotations: None,
        })
    }

    /// 只创建并删除固定的权限探测产物，不引用任何缓存 NAR。
    pub async fn check_delete_permission(&self) -> Result<(), OciError> {
        self.client.blobs().ensure_empty_config().await?;
        let candidate = self.client.run_manifest(
            "permission-check-v1",
            OCI_IMAGE_CONFIG_MEDIA_TYPE,
            EMPTY_CONFIG_DIGEST,
            EMPTY_CONFIG_SIZE,
        );
        let existing = self.manifest(CHECK_TAG).await?;
        let digest = if let Some((manifest, digest)) = existing {
            validate_kind(&manifest, "permission-check-v1", CHECK_TAG)?;
            if manifest.layers[0].digest != EMPTY_CONFIG_DIGEST {
                return Err(invalid(
                    CHECK_TAG,
                    "permission probe references unexpected data",
                ));
            }
            digest
        } else {
            let json = canonical_json(&to_value(candidate)?);
            self.client.manifests().put(CHECK_TAG, &json).await?;
            compute_sha256_digest(json.as_bytes())
        };
        let api = self.client.github()?;
        let versions = api.list_package_versions().await?;
        let version = versions
            .iter()
            .find(|version| {
                version.name == digest
                    && version
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.container.as_ref())
                        .is_some_and(|container| {
                            container
                                .tags
                                .as_deref()
                                .is_some_and(|tags| tags == [CHECK_TAG])
                        })
            })
            .ok_or_else(|| {
                invalid(
                    CHECK_TAG,
                    "cannot identify the exclusively owned permission probe version",
                )
            })?;
        api.delete_package_version(version.id).await?;
        if api
            .list_package_versions()
            .await?
            .iter()
            .any(|item| item.id == version.id)
        {
            return Err(invalid(
                CHECK_TAG,
                "permission probe version still exists after deletion",
            ));
        }
        Ok(())
    }
}

fn validate_kind(manifest: &OciImageManifest, kind: &str, target: &str) -> Result<(), OciError> {
    if manifest.layers.len() != 1
        || manifest.config.digest != EMPTY_CONFIG_DIGEST
        || manifest
            .annotations
            .as_ref()
            .and_then(|values| values.get(MANAGED_KIND))
            .map(String::as_str)
            != Some(kind)
    {
        return Err(invalid(
            target,
            "not an exclusively managed retention artifact",
        ));
    }
    Ok(())
}

impl<T: OciTransport> OciClient<T> {
    /// 仅索引和权限探测记录本次运行。固定空标记和路径清单不能携带来源和时间。
    pub(super) fn run_manifest(
        &self,
        kind: &str,
        media_type: &str,
        digest: &str,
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
    kind: &str,
    media_type: &str,
    digest: &str,
    size: u64,
) -> OciImageManifest {
    OciImageManifest {
        schema_version: 2,
        media_type: OCI_IMAGE_MANIFEST_MEDIA_TYPE.into(),
        config: OciDescriptor {
            media_type: OCI_IMAGE_CONFIG_MEDIA_TYPE.into(),
            digest: EMPTY_CONFIG_DIGEST.into(),
            size: EMPTY_CONFIG_SIZE,
            platform: None,
            annotations: None,
        },
        layers: vec![OciDescriptor {
            media_type: media_type.into(),
            digest: digest.into(),
            size,
            platform: None,
            annotations: None,
        }],
        annotations: Some(HashMap::from([(MANAGED_KIND.into(), kind.into())])),
    }
}

// 对象键排序，避免 HashMap 的随机顺序产生同一产物的多个清单版本。
pub(super) fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(values) => {
            let sorted: BTreeMap<_, _> = values.iter().collect();
            format!(
                "{{{}}}",
                sorted
                    .into_iter()
                    .map(|(key, value)| format!(
                        "{}:{}",
                        Value::String(key.clone()),
                        canonical_json(value)
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        _ => value.to_string(),
    }
}

fn invalid(target: &str, details: &str) -> OciError {
    OciError::InvalidDescriptor {
        target: target.into(),
        details: details.into(),
    }
}
