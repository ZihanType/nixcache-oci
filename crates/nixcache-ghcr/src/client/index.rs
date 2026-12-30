use crate::error::DescriptorError;
use crate::error::descriptor_error;
use crate::error::oci_error;
use error2::prelude::*;
use futures_util::{StreamExt, TryStreamExt, stream};
use nixcache_core::error::core_error;
use nixcache_core::widen;
use std::collections::BTreeMap;
use time::UtcDateTime;

use nixcache_core::{CacheIndexRoot, ShardBlobDigest, ShardDataPayload, ShardDescriptor};
use nixcache_core::{json::from_str, timestamp};

use super::{
    OciClient, UploadedLedger,
    manifest::ManifestUpload,
    retention::{MANAGED_KIND, ManagedKind},
};
use crate::{
    DescriptorMediaType as Media, ManifestReference, NUM_SHARDS, OciTag,
    codec::IndexCodec,
    error::OciError,
    integrity::ContentDigest,
    manifest::{
        CacheLayerMediaType, EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE, OciDescriptor,
        OciImageManifest,
    },
    transport::OciTransport,
    verify_size,
};

pub const INDEX_TAG: OciTag = OciTag::literal("cache-index");
const CREATED: &str = "org.opencontainers.image.created";

/// 冻结后保留提交原文、摘要及解析结果。层是否仍可读取由提交时的客户端复核。
#[must_use]
#[derive(Debug, Clone)]
pub struct PreparedIndex {
    upload: ManifestUpload,
    created: UtcDateTime,
}

impl PreparedIndex {
    pub fn parse(body: String) -> Result<Self, OciError> {
        Self::checked(ManifestUpload::parse(body).attach()?).attach()
    }

    fn checked(upload: ManifestUpload) -> Result<Self, OciError> {
        let created = index_layers(upload.image())
            .context(oci_error::InvalidDescriptor2)?
            .created;
        Ok(Self { upload, created })
    }

    pub fn manifest(&self) -> &OciImageManifest {
        self.upload.image()
    }
    pub fn body(&self) -> &str {
        self.upload.raw().body()
    }
    pub fn digest(&self) -> &ContentDigest {
        self.upload.raw().digest()
    }
    pub fn created(&self) -> UtcDateTime {
        self.created
    }
}

#[must_use]
pub(super) struct IndexLayers<'a> {
    root: &'a OciDescriptor,
    pub(super) ledger: &'a OciDescriptor,
    shards: &'a [OciDescriptor],
    created: UtcDateTime,
}

pub(super) fn index_layers(image: &OciImageManifest) -> Result<IndexLayers<'_>, DescriptorError> {
    let [root, ledger, shards @ ..] = image.layers() else {
        return descriptor_error::IndexLayers2.fail();
    };
    if image
        .annotations()
        .and_then(|a| a.get(MANAGED_KIND))
        .map(String::as_str)
        != Some(ManagedKind::Index.as_str())
        || image.config().digest.as_str() != EMPTY_CONFIG_DIGEST
        || image.config().size != EMPTY_CONFIG_SIZE
        || root.media_type != Media::Cache(CacheLayerMediaType::RootIndexV10Zstd)
        || root.size == 0
        || ledger.media_type != Media::Ledger
        || ledger.size == 0
        || shards.len() > NUM_SHARDS
        || shards.iter().any(|s| {
            s.media_type != Media::Cache(CacheLayerMediaType::ShardDataV10Zstd) || s.size == 0
        })
    {
        return descriptor_error::IndexLayers2.fail();
    }
    let created = image
        .annotations()
        .and_then(|a| a.get(CREATED))
        .and_then(|s| timestamp::parse(s))
        .context(descriptor_error::IndexCreated2)?;
    Ok(IndexLayers {
        root,
        ledger,
        shards,
        created,
    })
}

fn shard_layers(root: &CacheIndexRoot) -> Vec<OciDescriptor> {
    root.shards
        .iter()
        .filter_map(|s| s.blob_digest.as_ref().map(|digest| (s, digest)))
        .map(|(s, digest)| OciDescriptor {
            media_type: Media::Cache(CacheLayerMediaType::ShardDataV10Zstd),
            digest: ContentDigest::from(digest),
            size: s.compressed_size,
            platform: None,
            annotations: None,
        })
        .collect()
}

pub struct IndexClient<'a, T: OciTransport> {
    pub(super) client: &'a OciClient<T>,
}

impl<'a, T: OciTransport + Clone> IndexClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    pub async fn get_image_manifest<'r>(
        &self,
        reference: impl Into<ManifestReference<'r>>,
    ) -> Result<Option<(OciImageManifest, ContentDigest)>, OciError> {
        let reference = reference.into();
        let Some(raw) = self
            .client
            .manifests()
            .get_with_digest(reference)
            .await
            .attach()?
        else {
            return Ok(None);
        };
        let manifest = from_str::<OciImageManifest>(raw.body()).context(oci_error::Json2)?;
        manifest
            .validate_for(self.client.limits(), reference.as_str())
            .attach()?;
        Ok(Some((manifest, raw.into_digest())))
    }

    /// 所有客户端按同一份清单定位分片，避免读取到未提交的分平台状态。
    pub async fn get_sharded_root<'r>(
        &self,
        reference: impl Into<ManifestReference<'r>>,
    ) -> Result<Option<(CacheIndexRoot, ContentDigest)>, OciError> {
        let reference = reference.into();
        let Some((manifest, digest)) = self.get_image_manifest(reference).await.attach()? else {
            return Ok(None);
        };
        Ok(Some((
            self.decode_root_manifest(&manifest, reference)
                .await
                .attach()?,
            digest,
        )))
    }

    pub async fn decode_root_manifest<'r>(
        &self,
        manifest: &OciImageManifest,
        reference: impl Into<ManifestReference<'r>>,
    ) -> Result<CacheIndexRoot, OciError> {
        manifest
            .validate_for(self.client.limits(), reference.into().as_str())
            .attach()?;
        let IndexLayers {
            root: layer,
            shards,
            ..
        } = index_layers(manifest).context(oci_error::InvalidDescriptor2)?;
        let blob_bytes = self
            .client
            .blobs()
            .get_metadata_descriptor(layer)
            .await
            .attach()?;
        let decoded = IndexCodec::decode_zstd(
            &blob_bytes,
            layer.media_type.as_str(),
            self.client.limits().max_index_uncompressed_bytes(),
        )
        .attach()?;
        let root_data: CacheIndexRoot = decoded.value;
        root_data
            .validate_for(
                self.client.repo(),
                self.client.endpoint().authority(),
                self.client.limits(),
            )
            .context(oci_error::Core2)?;
        for shard in &root_data.shards {
            if let Some(blob) = &shard.blob_digest
                && shard.compressed_size > self.client.limits().max_buffered_blob_bytes()
            {
                return oci_error::SizeLimitExceeded2 {
                    target: blob.to_string(),
                    limit: self.client.limits().max_buffered_blob_bytes(),
                    actual: shard.compressed_size,
                }
                .fail();
            }
        }
        if shards != shard_layers(&root_data) {
            return Err(descriptor_error::IndexLayers2
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        Ok(root_data)
    }

    /// 只有完成本包校验并上传的账本可以进入生产清单。
    ///
    /// ~~~compile_fail
    /// use nixcache_ghcr::{CacheIndexRoot, IndexClient, MockRouterTransport, OciDescriptor};
    /// use time::UtcDateTime;
    /// async fn forge(index: IndexClient<'_, MockRouterTransport>, root: &CacheIndexRoot, layer: &OciDescriptor) {
    ///     index.prepare(root, layer, UtcDateTime::now()).await.unwrap();
    /// }
    /// ~~~
    pub async fn prepare(
        &self,
        root: &CacheIndexRoot,
        ledger: &UploadedLedger,
        now: UtcDateTime,
    ) -> Result<PreparedIndex, OciError> {
        root.validate_for(
            self.client.repo(),
            self.client.authority(),
            self.client.limits(),
        )
        .context(oci_error::Core2)?;
        let ledger = ledger.for_client(self.client).attach()?;
        let shards = shard_layers(root);
        self.client.blobs().ensure_empty_config().await.attach()?;
        let (digest, size, _) = self
            .client
            .blobs()
            .push_zstd_metadata(root)
            .await
            .attach()?;
        let mut layers = vec![
            OciDescriptor {
                media_type: Media::Cache(CacheLayerMediaType::RootIndexV10Zstd),
                digest,
                size,
                platform: None,
                annotations: None,
            },
            ledger,
        ];
        layers.extend(shards);
        let mut image = OciImageManifest::managed(
            layers,
            BTreeMap::from([(MANAGED_KIND.into(), ManagedKind::Index.as_str().into())]),
        );
        self.client.annotate_run(&mut image, now);
        self.freeze(image).attach()
    }

    /// 纯续期保留原始根和分片描述符，避免编码或压缩实现的变更导致重写。
    pub fn renew(
        &self,
        original: &OciImageManifest,
        ledger: &UploadedLedger,
        now: UtcDateTime,
    ) -> Result<PreparedIndex, OciError> {
        let IndexLayers { root, shards, .. } =
            index_layers(original).context(oci_error::InvalidDescriptor2)?;
        let mut layers = vec![root.clone(), ledger.for_client(self.client)?];
        layers.extend_from_slice(shards);
        let mut image = OciImageManifest::managed(
            layers,
            original
                .annotations()
                .cloned()
                .context(descriptor_error::IndexLayers2)
                .context(oci_error::InvalidDescriptor2)?,
        );
        image.annotate(CREATED, timestamp::precise_offset(now));
        self.freeze(image).attach()
    }

    fn freeze(&self, image: OciImageManifest) -> Result<PreparedIndex, OciError> {
        image
            .validate_for(self.client.limits(), INDEX_TAG.as_str())
            .attach()?;
        let prepared = PreparedIndex::checked(ManifestUpload::encode(image).attach()?).attach()?;
        self.check_limits(&prepared).attach()?;
        Ok(prepared)
    }

    fn check_limits(&self, prepared: &PreparedIndex) -> Result<(), OciError> {
        let limit = self.client.limits().max_manifest_bytes();
        let actual = widen(prepared.body().len());
        if actual > limit {
            return oci_error::SizeLimitExceeded2 {
                target: INDEX_TAG.to_string(),
                limit,
                actual,
            }
            .fail();
        }
        prepared
            .manifest()
            .validate_for(self.client.limits(), INDEX_TAG.as_str())
            .attach()
    }

    /// 即使本地缓存命中，也不能凭旧副本提交当前已缺失的层。
    async fn ready(&self, prepared: &PreparedIndex) -> Result<(), OciError> {
        self.check_limits(prepared).attach()?;
        let image = prepared.manifest();
        let concurrency = self.client.limits().max_parallel_reads();
        stream::iter(image.layers())
            .map(Ok)
            .try_for_each_concurrent(concurrency, |layer| async move {
                let digest = &layer.digest;
                let actual = self
                    .client
                    .blobs()
                    .head_size(digest)
                    .await
                    .attach()?
                    .ok_or_else(|| {
                        oci_error::BlobNotFound2 {
                            digest: digest.clone(),
                        }
                        .build()
                    })?;
                verify_size(digest.as_str(), layer.size, actual).attach()
            })
            .await
            .attach()?;
        let root = self
            .decode_root_manifest(image, &INDEX_TAG)
            .await
            .attach()?;
        let ledger = self
            .client
            .retention()
            .read_ledger(image)
            .await
            .attach()?
            .context(descriptor_error::Ledger2)
            .context(oci_error::InvalidDescriptor2)?;
        if ledger.repo != root.repo || ledger.registry != root.registry {
            return Err(descriptor_error::ForeignLedger2
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        Ok(())
    }

    /// ~~~compile_fail
    /// use nixcache_ghcr::{IndexClient, MockRouterTransport};
    /// async fn raw(index: IndexClient<'_, MockRouterTransport>) {
    ///     index.commit_prepared("{}").await.unwrap();
    /// }
    /// ~~~
    pub async fn commit_prepared(&self, prepared: &PreparedIndex) -> Result<(), OciError> {
        self.ready(prepared).await.attach()?;
        let manifests = self.client.manifests();
        manifests.put(&INDEX_TAG, &prepared.upload).await.attach()?;
        manifests
            .confirm_commit(&INDEX_TAG, prepared.digest())
            .await
            .attach()
    }

    /// 首次提交只允许创建标签，后续提交允许替换。两者使用相同的回读校验。
    pub async fn create(&self, prepared: &PreparedIndex) -> Result<bool, OciError> {
        self.ready(prepared).await.attach()?;
        let manifests = self.client.manifests();
        if !manifests
            .create(&INDEX_TAG, &prepared.upload)
            .await
            .attach()?
        {
            return Ok(false);
        }
        manifests
            .confirm_commit(&INDEX_TAG, prepared.digest())
            .await
            .attach()?;
        Ok(true)
    }

    pub async fn get_shard_data(
        &self,
        descriptor: &ShardDescriptor,
    ) -> Result<ShardDataPayload, OciError> {
        descriptor.validate_structure().context(oci_error::Core2)?;
        let Some(blob) = &descriptor.blob_digest else {
            return ShardDataPayload::new(descriptor.shard_id).context(oci_error::Core2);
        };
        let blob_descriptor = OciDescriptor {
            media_type: Media::Cache(CacheLayerMediaType::ShardDataV10Zstd),
            digest: ContentDigest::from(blob),
            size: descriptor.compressed_size,
            platform: None,
            annotations: None,
        };
        let blob_bytes = self
            .client
            .blobs()
            .get_metadata_descriptor(&blob_descriptor)
            .await
            .attach()?;
        let decoded = IndexCodec::decode_zstd(
            &blob_bytes,
            CacheLayerMediaType::SHARD_DATA_V10_ZSTD,
            self.client.limits().max_index_uncompressed_bytes(),
        )
        .attach()?;
        if decoded.uncompressed_size != descriptor.uncompressed_size {
            return oci_error::SizeMismatch2 {
                target: blob.to_string(),
                expected: descriptor.uncompressed_size,
                actual: decoded.uncompressed_size,
            }
            .fail();
        }
        let payload: ShardDataPayload = decoded.value;
        payload
            .validate_for(descriptor.shard_id, self.client.limits())
            .context(oci_error::Core2)?;
        if payload.len() != descriptor.entry_count {
            return oci_error::SizeMismatch2 {
                target: blob.to_string(),
                expected: widen(descriptor.entry_count),
                actual: widen(payload.len()),
            }
            .fail();
        }
        payload
            .validate_merkle_hash(&descriptor.merkle_hash)
            .context(oci_error::Core2)?;
        Ok(payload)
    }

    pub async fn push_shard_data(
        &self,
        payload: &ShardDataPayload,
    ) -> Result<(ShardBlobDigest, u64, u64), OciError> {
        payload
            .validate_for(payload.shard_id, self.client.limits())
            .context(oci_error::Core2)?;
        let (blob, compressed, raw) = self
            .client
            .blobs()
            .push_zstd_metadata(payload)
            .await
            .attach()?;
        Ok((
            ShardBlobDigest::parse(blob.as_str())
                .context(core_error::Type2)
                .context(oci_error::Core2)?,
            compressed,
            raw,
        ))
    }
}
