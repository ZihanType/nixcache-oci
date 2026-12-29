use crate::error::DescriptorError;
use std::time::Duration;

use nixcache_core::json::from_str;
use nixcache_core::{CacheIndexRoot, ShardDataPayload, ShardDescriptor};

use super::{
    OciClient,
    retention::{MANAGED_KIND, ManagedKind},
};
use crate::{
    DescriptorMediaType as Media,
    codec::IndexCodec,
    error::OciError,
    integrity::ContentDigest,
    manifest::{
        CacheLayerMediaType, EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE, OciDescriptor,
        OciImageManifest,
    },
    transport::OciTransport,
};

fn shard_layers(root: &CacheIndexRoot) -> Result<Vec<OciDescriptor>, OciError> {
    root.shards
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| {
            Ok(OciDescriptor {
                media_type: Media::Cache(CacheLayerMediaType::ShardDataV10Zstd),
                digest: ContentDigest::parse(&s.blob_digest)?,
                size: s.compressed_size,
                platform: None,
                annotations: None,
            })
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
            details: DescriptorError::IndexLayers,
        };
        if manifest
            .annotations
            .as_ref()
            .and_then(|a| a.get(MANAGED_KIND))
            .map(String::as_str)
            != Some(ManagedKind::Index.as_str())
            || !manifest
                .layers
                .get(1)
                .is_some_and(|layer| layer.media_type == Media::Ledger && layer.size > 0)
        {
            return Err(invalid());
        }
        let layer = manifest.layers.first().ok_or_else(invalid)?;
        if layer.media_type != Media::Cache(CacheLayerMediaType::RootIndexV10Zstd)
            || manifest.config.digest.as_str() != EMPTY_CONFIG_DIGEST
            || manifest.config.size != EMPTY_CONFIG_SIZE
        {
            return Err(invalid());
        }
        let blob_bytes = self.client.blobs().get_metadata_descriptor(layer).await?;
        let decoded = IndexCodec::decode_zstd(
            &blob_bytes,
            layer.media_type.as_str(),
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
        if manifest.layers[2..] != shard_layers(&root_data)? {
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
        if ledger.media_type != Media::Ledger || ledger.size == 0 {
            return Err(OciError::InvalidDescriptor {
                target: tag.to_owned(),
                details: DescriptorError::Ledger,
            });
        }
        self.client.blobs().ensure_empty_config().await?;
        let (digest, size, _) = self.client.blobs().push_zstd_metadata(root).await?;
        let mut manifest = self.client.run_manifest(
            ManagedKind::Index,
            Media::Cache(CacheLayerMediaType::RootIndexV10Zstd),
            digest,
            size,
        );
        manifest.layers.push(ledger.clone());
        manifest.layers.extend(shard_layers(root)?);
        manifest.validate_for(self.client.limits(), tag)?;
        Ok(manifest.to_json_string()?)
    }

    /// 只发送已冻结的清单，避免重新序列化改变时间戳或注释顺序。
    pub async fn commit_prepared(&self, tag: &str, body: &str) -> Result<(), OciError> {
        self.client.manifests().put(tag, body).await?;
        self.confirm_commit(tag, body).await
    }

    /// 首次提交只允许创建标签，后续提交允许替换。两者使用相同的回读校验。
    pub async fn create(&self, tag: &str, body: &str) -> Result<bool, OciError> {
        if !self.client.manifests().create(tag, body).await? {
            return Ok(false);
        }
        self.confirm_commit(tag, body).await?;
        Ok(true)
    }

    async fn confirm_commit(&self, tag: &str, body: &str) -> Result<(), OciError> {
        let expected = ContentDigest::from_bytes(body.as_bytes());
        let manifests = self.client.manifests();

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

    pub async fn get_shard_data(
        &self,
        descriptor: &ShardDescriptor,
    ) -> Result<ShardDataPayload, OciError> {
        descriptor.validate_structure()?;
        if descriptor.is_empty() {
            return Ok(ShardDataPayload::new(descriptor.shard_id)?);
        }
        let blob_descriptor = OciDescriptor {
            media_type: Media::Cache(CacheLayerMediaType::ShardDataV10Zstd),
            digest: ContentDigest::parse(&descriptor.blob_digest)?,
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
            CacheLayerMediaType::SHARD_DATA_V10_ZSTD,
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
