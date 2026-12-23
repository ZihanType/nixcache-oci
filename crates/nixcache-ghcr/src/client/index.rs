use std::time::Duration;

use nixcache_core::{CacheIndexRoot, ShardDataPayload, ShardDescriptor};
use serde_json::from_str;

use super::{
    OciClient,
    retention::{INDEX_KIND, LEDGER_MEDIA_TYPE, MANAGED_KIND, artifact_manifest},
};
use crate::{
    codec::IndexCodec,
    error::OciError,
    integrity::ContentDigest,
    manifest::{
        CacheLayerMediaTypeV10, EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE, OciDescriptor,
        OciImageManifest,
    },
    transport::OciTransport,
};

fn shard_layers(root: &CacheIndexRoot) -> Vec<OciDescriptor> {
    root.shards
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| OciDescriptor {
            media_type: CacheLayerMediaTypeV10::SHARD_DATA_V10_ZSTD.into(),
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
                let manifest = from_str::<OciImageManifest>(&json)?;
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
            details: "expected a committed v10 global index and ledger".into(),
        };
        if manifest
            .annotations
            .as_ref()
            .and_then(|a| a.get(MANAGED_KIND))
            .map(String::as_str)
            != Some(INDEX_KIND)
            || !manifest
                .layers
                .get(1)
                .is_some_and(|layer| layer.media_type == LEDGER_MEDIA_TYPE && layer.size > 0)
        {
            return Err(invalid());
        }
        let layer = manifest.layers.first().ok_or_else(invalid)?;
        if layer.media_type != CacheLayerMediaTypeV10::ROOT_INDEX_V10_ZSTD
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
        if manifest.layers[2..] != shard_layers(&root_data) {
            return Err(invalid());
        }
        Ok(root_data)
    }

    /// 单次替换 cache-index。同一清单持有所有分片的引用和已校验的账本摘要。
    pub async fn commit(
        &self,
        tag: &str,
        root: &CacheIndexRoot,
        ledger: &OciDescriptor,
    ) -> Result<(), OciError> {
        let body = self.prepare(tag, root, ledger).await?;
        self.commit_prepared(tag, &body).await
    }

    /// 上传不可变层并冻结即将提交的原始字节，保存计划期间不改生产标签。
    pub async fn prepare(
        &self,
        tag: &str,
        root: &CacheIndexRoot,
        ledger: &OciDescriptor,
    ) -> Result<String, OciError> {
        root.validate_for(
            self.client.repo(),
            self.client.authority(),
            self.client.limits(),
        )?;
        if ledger.media_type != LEDGER_MEDIA_TYPE || ledger.size == 0 {
            return Err(OciError::InvalidDescriptor {
                target: tag.to_owned(),
                details: "invalid ledger layer".into(),
            });
        }
        ContentDigest::parse(&ledger.digest)?;
        self.client.blobs().ensure_empty_config().await?;
        let (digest, size, _) = self.client.blobs().push_zstd_metadata(root).await?;
        let mut manifest = artifact_manifest(
            INDEX_KIND,
            CacheLayerMediaTypeV10::ROOT_INDEX_V10_ZSTD,
            digest.as_str(),
            size,
        );
        manifest.layers.push(ledger.clone());
        manifest.layers.extend(shard_layers(root));
        manifest.validate_for(self.client.limits(), tag)?;
        Ok(manifest.to_json_string()?)
    }

    /// 只发送已冻结的清单，避免重新序列化改变时间戳或注释顺序。
    pub async fn commit_prepared(&self, tag: &str, body: &str) -> Result<(), OciError> {
        let expected = ContentDigest::from_bytes(body.as_bytes());
        let manifests = self.client.manifests();
        manifests.put(tag, body).await?;

        // GC 在移除引用和确认物理删除后会连续提交。同一标签可能短暂返回前一版。
        // 沿用首次建包的可见性等待时间，只重读可变标签，绝不重放写入。
        let mut actual = None;
        for delay in [0, 1, 2, 4] {
            if delay != 0 {
                self.client
                    .transport()
                    .sleep(Duration::from_secs(delay))
                    .await;
            }
            actual = manifests
                .get_with_digest(tag)
                .await?
                .map(|(_, digest)| digest);
            if actual.as_deref() == Some(expected.as_str()) {
                return Ok(());
            }
        }
        Err(OciError::IndexNotVisible {
            tag: tag.into(),
            expected: expected.as_str().to_owned(),
            actual: actual.unwrap_or_else(|| "404".into()),
        })
    }

    fn initial_marker() -> OciImageManifest {
        let mut manifest = artifact_manifest(
            "initializing-v10",
            "application/vnd.nixcache.empty.v10+json",
            EMPTY_CONFIG_DIGEST,
            EMPTY_CONFIG_SIZE,
        );
        if let Some(annotations) = &mut manifest.annotations {
            annotations.retain(|key, _| key == MANAGED_KIND);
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
        if descriptor.is_empty() {
            return Ok(ShardDataPayload::new(descriptor.shard_id)?);
        }
        let blob_descriptor = OciDescriptor {
            media_type: CacheLayerMediaTypeV10::SHARD_DATA_V10_ZSTD.to_string(),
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
            CacheLayerMediaTypeV10::SHARD_DATA_V10_ZSTD,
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
        payload.validate_for(payload.shard_id, self.client.limits())?;
        self.client.blobs().push_zstd_metadata(payload).await.map(
            |(digest, compressed, uncompressed)| (digest.to_string(), compressed, uncompressed),
        )
    }
}
