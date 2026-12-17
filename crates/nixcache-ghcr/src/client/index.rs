use super::{
    OciClient,
    retention::{UPLOAD_LEDGER_ANNOTATION, artifact_manifest},
};
use crate::{
    codec::IndexCodec,
    error::OciError,
    integrity::ContentDigest,
    manifest::{CacheLayerMediaTypeV9, EMPTY_CONFIG_DIGEST, OciDescriptor, OciImageManifest},
    transport::OciTransport,
};
use nixcache_core::{CacheIndexRoot, NUM_SHARDS, ShardDataPayload, ShardDescriptor};

fn shard_layers(root: &CacheIndexRoot) -> Vec<OciDescriptor> {
    root.shards
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| OciDescriptor {
            media_type: CacheLayerMediaTypeV9::SHARD_DATA_V9_ZSTD.into(),
            digest: s.blob_digest.clone(),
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

    pub async fn get_image_manifest(
        &self,
        tag: &str,
    ) -> Result<Option<(OciImageManifest, String)>, OciError> {
        match self.client.manifests().get_with_digest(tag).await? {
            Some((json, digest)) => {
                let manifest = serde_json::from_str::<OciImageManifest>(&json)?;
                manifest.validate_for(self.client.limits(), tag)?;
                Ok(Some((manifest, digest)))
            }
            None => Ok(None),
        }
    }

    /// 所有客户端按同一份清单定位分片，避免读取到未提交的分平台状态。
    pub async fn get_sharded_root(
        &self,
        tag: &str,
    ) -> Result<Option<(CacheIndexRoot, String)>, OciError> {
        let Some((manifest, digest)) = self.get_image_manifest(tag).await? else {
            return Ok(None);
        };
        Ok(Some((
            self.decode_root_manifest(&manifest, tag).await?,
            digest,
        )))
    }

    pub async fn decode_root_manifest(
        &self,
        manifest: &OciImageManifest,
        target: &str,
    ) -> Result<CacheIndexRoot, OciError> {
        manifest.validate_for(self.client.limits(), target)?;
        let invalid = || OciError::InvalidDescriptor {
            target: target.to_owned(),
            details: "expected a committed v9 global index and ledger".into(),
        };
        let annotations = manifest.annotations.as_ref().ok_or_else(invalid)?;
        ContentDigest::parse(
            annotations
                .get(UPLOAD_LEDGER_ANNOTATION)
                .ok_or_else(invalid)?,
        )?;
        let layer = manifest.layers.first().ok_or_else(invalid)?;
        if layer.media_type != CacheLayerMediaTypeV9::ROOT_INDEX_V9_ZSTD
            || manifest.config.digest != EMPTY_CONFIG_DIGEST
        {
            return Err(invalid());
        }
        let blob_bytes = self.client.blobs().get_metadata_descriptor(layer).await?;
        let decoded = IndexCodec::decode_zstd(
            &blob_bytes,
            &layer.media_type,
            self.client.limits().max_index_uncompressed_bytes(),
        )?;
        let root_data: CacheIndexRoot = decoded.value;
        root_data.validate_for(
            self.client.repo(),
            self.client.endpoint().authority(),
            self.client.limits(),
        )?;
        for shard in &root_data.shards {
            if !shard.is_empty()
                && shard.compressed_size > self.client.limits().max_buffered_blob_bytes()
            {
                return Err(OciError::SizeLimitExceeded {
                    target: shard.blob_digest.clone(),
                    limit: self.client.limits().max_buffered_blob_bytes(),
                    actual: shard.compressed_size,
                });
            }
        }
        if manifest.layers[1..] != shard_layers(&root_data) {
            return Err(invalid());
        }
        Ok(root_data)
    }

    /// 单次替换 cache-index。同一清单持有所有分片的引用和已校验的账本摘要。
    pub async fn commit(
        &self,
        tag: &str,
        root: &CacheIndexRoot,
        ledger: &str,
    ) -> Result<(), OciError> {
        root.validate_for(
            self.client.repo(),
            self.client.authority(),
            self.client.limits(),
        )?;
        ContentDigest::parse(ledger)?;
        self.client.blobs().ensure_empty_config().await?;
        let (digest, size, _) = self.client.blobs().push_zstd_metadata(root).await?;
        let mut manifest = artifact_manifest(
            "global-index-v9",
            CacheLayerMediaTypeV9::ROOT_INDEX_V9_ZSTD,
            digest.as_str(),
            size,
        );
        manifest.layers.extend(shard_layers(root));
        manifest
            .annotations
            .get_or_insert_default()
            .insert(UPLOAD_LEDGER_ANNOTATION.into(), ledger.into());
        manifest.validate_for(self.client.limits(), tag)?;
        self.client
            .manifests()
            .put(tag, &manifest.to_json_string()?)
            .await?;
        Ok(())
    }

    fn initial_marker() -> OciImageManifest {
        let mut manifest = artifact_manifest(
            "initializing-v9",
            "application/vnd.nixcache.empty.v9+json",
            EMPTY_CONFIG_DIGEST,
            2,
        );
        if let Some(annotations) = &mut manifest.annotations {
            annotations.retain(|key, _| key == "org.nixos.nixcache.managed");
        }
        manifest
    }

    pub fn is_initial_marker(&self, manifest: &OciImageManifest) -> bool {
        manifest == &Self::initial_marker()
    }

    pub async fn write_initial_marker(&self, tag: &str) -> Result<(), OciError> {
        self.client.blobs().ensure_empty_config().await?;
        let manifest = Self::initial_marker();
        self.client
            .manifests()
            .put(tag, &manifest.to_json_string()?)
            .await?;
        Ok(())
    }

    pub async fn get_shard_data(
        &self,
        descriptor: &ShardDescriptor,
    ) -> Result<ShardDataPayload, OciError> {
        descriptor.validate_structure()?;
        if descriptor.entry_count == 0 {
            if descriptor.shard_id >= NUM_SHARDS as u16
                || !descriptor.blob_digest.is_empty()
                || descriptor.compressed_size != 0
                || descriptor.uncompressed_size != 0
                || descriptor.merkle_hash
                    != ShardDataPayload::new(descriptor.shard_id)?.compute_merkle_hash()?
            {
                return Err(OciError::InvalidDescriptor {
                    target: descriptor.shard_id.to_string(),
                    details: "empty shard descriptor has non-empty metadata".to_string(),
                });
            }
            return Ok(ShardDataPayload::new(descriptor.shard_id)?);
        }
        let blob_descriptor = OciDescriptor {
            media_type: CacheLayerMediaTypeV9::SHARD_DATA_V9_ZSTD.to_string(),
            digest: descriptor.blob_digest.clone(),
            size: descriptor.compressed_size,
            platform: None,
            annotations: None,
        };
        let blob_bytes = self
            .client
            .blobs()
            .get_metadata_descriptor(&blob_descriptor)
            .await?;
        let decoded = IndexCodec::decode_zstd(
            &blob_bytes,
            CacheLayerMediaTypeV9::SHARD_DATA_V9_ZSTD,
            self.client.limits().max_index_uncompressed_bytes(),
        )?;
        if decoded.uncompressed_size != descriptor.uncompressed_size {
            return Err(OciError::SizeMismatch {
                target: descriptor.blob_digest.clone(),
                expected: descriptor.uncompressed_size,
                actual: decoded.uncompressed_size,
            });
        }
        let payload: ShardDataPayload = decoded.value;
        payload.validate_for(descriptor.shard_id, self.client.limits())?;
        if payload.len() != descriptor.entry_count {
            return Err(OciError::SizeMismatch {
                target: descriptor.blob_digest.clone(),
                expected: descriptor.entry_count as u64,
                actual: payload.len() as u64,
            });
        }
        payload.validate_merkle_hash(&descriptor.merkle_hash)?;
        Ok(payload)
    }

    pub async fn push_shard_data(
        &self,
        payload: &ShardDataPayload,
    ) -> Result<(String, u64, u64), OciError> {
        payload.validate_structure()?;
        self.client.blobs().push_zstd_metadata(payload).await.map(
            |(digest, compressed, uncompressed)| (digest.to_string(), compressed, uncompressed),
        )
    }
}
