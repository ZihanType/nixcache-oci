use std::collections::{HashMap, HashSet};

use nixcache_core::{SystemArch, timestamp};
use serde::{Deserialize, Serialize};
use time::UtcDateTime;

use crate::{error::OciError, integrity::ContentDigest, limits::OciReadLimits};

pub const OCI_IMAGE_MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
pub const OCI_IMAGE_INDEX_MEDIA_TYPE: &str = "application/vnd.oci.image.index.v1+json";
pub const OCI_IMAGE_CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.image.config.v1+json";
pub(crate) const NAR_MEDIA_TYPE: &str = "application/vnd.nixcache.nar.v1";

/// 独立于旧 GHCR 索引格式。旧包的建包标记不能证明已按原名重建。
pub const INITIAL_MARKER: &str = "nixcache-initialized";

/// OCI 空配置 Blob Sha256 散列常量 ("{}" 的 sha256 结果)
pub const EMPTY_CONFIG_DIGEST: &str =
    "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
/// OCI 空配置 Blob 大小 (2 字节)
pub const EMPTY_CONFIG_SIZE: u64 = 2;

/// Schema v10 媒体类型静态常量
pub struct CacheLayerMediaTypeV10;

impl CacheLayerMediaTypeV10 {
    pub const ROOT_INDEX_V10_ZSTD: &'static str = "application/vnd.nix.cache.root.v10+msgpack+zstd";
    pub const SHARD_DATA_V10_ZSTD: &'static str =
        "application/vnd.nix.cache.shard.v10+msgpack+zstd";
}

/// 强类型 OCI NixCache Layer 媒体类型 (Schema v10)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheLayerMediaType {
    RootIndexV10Zstd,
    ShardDataV10Zstd,
}

impl CacheLayerMediaType {
    pub const ROOT_INDEX_V10_ZSTD: &'static str = CacheLayerMediaTypeV10::ROOT_INDEX_V10_ZSTD;
    pub const SHARD_DATA_V10_ZSTD: &'static str = CacheLayerMediaTypeV10::SHARD_DATA_V10_ZSTD;

    /// 从媒体类型字符串严格解析
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            Self::ROOT_INDEX_V10_ZSTD => Some(Self::RootIndexV10Zstd),
            Self::SHARD_DATA_V10_ZSTD => Some(Self::ShardDataV10Zstd),
            _ => None,
        }
    }

    /// 转换为静态媒体类型字符串
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::RootIndexV10Zstd => Self::ROOT_INDEX_V10_ZSTD,
            Self::ShardDataV10Zstd => Self::SHARD_DATA_V10_ZSTD,
        }
    }

    /// 是否为分片根目录索引类型
    pub const fn is_root_index(&self) -> bool {
        matches!(self, Self::RootIndexV10Zstd)
    }

    /// 是否为分片数据类型
    pub const fn is_shard_data(&self) -> bool {
        matches!(self, Self::ShardDataV10Zstd)
    }
}

/// OCI Platform 结构
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct OciPlatform {
    pub architecture: String,
    pub os: String,
    pub variant: Option<String>,
    #[serde(rename = "os.features")]
    pub os_features: Vec<String>,
}

impl OciPlatform {
    pub fn new(os: impl Into<String>, architecture: impl Into<String>) -> Self {
        Self {
            os: os.into(),
            architecture: architecture.into(),
            variant: None,
            os_features: Vec::new(),
        }
    }

    pub fn with_variant(mut self, variant: impl Into<String>) -> Self {
        self.variant = Some(variant.into());
        self
    }

    pub fn from_system(system: &SystemArch) -> Self {
        let (os, arch, variant) = system.to_oci_platform_tuple();
        Self {
            os: os.to_string(),
            architecture: arch.to_string(),
            variant: variant.map(|v| v.to_string()),
            os_features: Vec::new(),
        }
    }

    pub fn to_system(&self) -> SystemArch {
        SystemArch::from_oci(&self.os, &self.architecture, self.variant.as_deref())
    }
}

/// 强类型 OCI 内容描述符 (Content Descriptor，支持 Image Index 平台路由)
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct OciDescriptor {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub digest: String,
    pub size: u64,
    pub platform: Option<OciPlatform>,
    pub annotations: Option<HashMap<String, String>>,
}

impl OciDescriptor {
    pub fn validate_for(&self, target: &str, max_size: u64) -> Result<(), OciError> {
        ContentDigest::parse(&self.digest).map_err(|_| OciError::InvalidDescriptor {
            target: target.to_string(),
            details: "descriptor digest is not a canonical SHA-256 digest".to_string(),
        })?;
        if self.size > max_size {
            return Err(OciError::SizeLimitExceeded {
                target: target.to_string(),
                limit: max_size,
                actual: self.size,
            });
        }
        if self.media_type.trim().is_empty() {
            return Err(OciError::InvalidDescriptor {
                target: target.to_string(),
                details: "descriptor media type is empty".to_string(),
            });
        }
        Ok(())
    }
}

/// 强类型 OCI Image Index 规范结构体
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct OciImageIndex {
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub manifests: Vec<OciDescriptor>,
    pub annotations: Option<HashMap<String, String>>,
}

impl Default for OciImageIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl OciImageIndex {
    pub fn new() -> Self {
        Self {
            schema_version: 2,
            media_type: OCI_IMAGE_INDEX_MEDIA_TYPE.to_string(),
            manifests: Vec::new(),
            annotations: None,
        }
    }

    /// 序列化为 JSON 字符串
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    pub fn validate_for(&self, limits: &OciReadLimits, target: &str) -> Result<(), OciError> {
        if self.schema_version != 2 {
            return Err(OciError::InvalidDescriptor {
                target: target.to_string(),
                details: "image index schemaVersion must be 2".to_string(),
            });
        }
        if self.media_type != OCI_IMAGE_INDEX_MEDIA_TYPE {
            return Err(OciError::InvalidDescriptor {
                target: target.to_string(),
                details: "image index mediaType is not the OCI image index type".to_string(),
            });
        }
        if self.manifests.len() as u64 > limits.max_image_index_descriptors() {
            return Err(OciError::SizeLimitExceeded {
                target: target.to_string(),
                limit: limits.max_image_index_descriptors(),
                actual: self.manifests.len() as u64,
            });
        }
        let mut systems = HashSet::new();
        for descriptor in &self.manifests {
            descriptor.validate_for(target, limits.max_manifest_bytes())?;
            if descriptor.media_type != OCI_IMAGE_MANIFEST_MEDIA_TYPE {
                return Err(OciError::InvalidDescriptor {
                    target: descriptor.digest.clone(),
                    details: "image index child is not an OCI image manifest".to_string(),
                });
            }
            let platform_system = descriptor.platform.as_ref().map(OciPlatform::to_system);
            let annotation_system = descriptor
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get("org.nixos.nixcache.system"))
                .map(|system| SystemArch::from(system.as_str()));
            if platform_system.is_some_and(|system| !system.is_known())
                || annotation_system.is_some_and(|system| !system.is_known())
                || matches!((platform_system, annotation_system), (Some(a), Some(b)) if a != b)
            {
                return Err(OciError::InvalidDescriptor {
                    target: descriptor.digest.clone(),
                    details: "descriptor platform is unknown or inconsistent".to_string(),
                });
            }
            let system = platform_system
                .or(annotation_system)
                .filter(SystemArch::is_known)
                .ok_or_else(|| OciError::InvalidDescriptor {
                    target: descriptor.digest.clone(),
                    details: "image index child has no known platform".to_string(),
                })?;
            if !systems.insert(system) {
                return Err(OciError::InvalidDescriptor {
                    target: descriptor.digest.clone(),
                    details: "image index contains duplicate platforms".to_string(),
                });
            }
        }
        Ok(())
    }
}

/// 强类型 OCI Image Manifest 规范结构体
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct OciImageManifest {
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub config: OciDescriptor,
    pub layers: Vec<OciDescriptor>,
    pub annotations: Option<HashMap<String, String>>,
}

impl OciImageManifest {
    /// 序列化为 JSON 字符串
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    pub fn validate_for(&self, limits: &OciReadLimits, target: &str) -> Result<(), OciError> {
        if self.schema_version != 2 {
            return Err(OciError::InvalidDescriptor {
                target: target.to_string(),
                details: "image manifest schemaVersion must be 2".to_string(),
            });
        }
        if self.media_type != OCI_IMAGE_MANIFEST_MEDIA_TYPE {
            return Err(OciError::InvalidDescriptor {
                target: target.to_string(),
                details: "image manifest mediaType is not the OCI image manifest type".to_string(),
            });
        }
        // 生产清单引用根、账本和所有非空分片。其余受控清单仍只能指向唯一一层。
        let max_layers =
            if self.layers.first().is_some_and(|layer| {
                layer.media_type == CacheLayerMediaTypeV10::ROOT_INDEX_V10_ZSTD
            }) {
                limits.max_manifest_layers()
            } else {
                limits.max_manifest_layers().min(1)
            };
        if self.layers.len() as u64 > max_layers {
            return Err(OciError::SizeLimitExceeded {
                target: target.to_string(),
                limit: max_layers,
                actual: self.layers.len() as u64,
            });
        }
        self.config
            .validate_for(target, limits.max_buffered_blob_bytes())?;
        if self.config.media_type != OCI_IMAGE_CONFIG_MEDIA_TYPE {
            return Err(OciError::InvalidDescriptor {
                target: target.to_string(),
                details: "manifest config has an invalid media type".to_string(),
            });
        }
        for layer in &self.layers {
            // NAR 清单只描述流式归档；其声明大小不能套用内存元数据的上限。
            let max_size = if layer.media_type == NAR_MEDIA_TYPE {
                limits.max_streamed_blob_bytes()
            } else {
                limits.max_buffered_blob_bytes()
            };
            layer.validate_for(target, max_size)?;
        }
        Ok(())
    }

    /// 提取第一层 Layer 的 Digest
    pub fn first_layer_digest(&self) -> Option<&str> {
        self.layers.first().map(|l| l.digest.as_str())
    }
}

/// 强类型 OCI 产物清单枚举 (完整支持 Image Index 与 Image Manifest)
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum OciArtifactManifest {
    Index(OciImageIndex),
    Manifest(OciImageManifest),
}

impl OciArtifactManifest {
    /// 序列化为 JSON 字符串
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// 获取底层 Schema Version
    pub fn schema_version(&self) -> u32 {
        match self {
            Self::Index(idx) => idx.schema_version,
            Self::Manifest(m) => m.schema_version,
        }
    }

    /// 获取底层 MediaType
    pub fn media_type(&self) -> &str {
        match self {
            Self::Index(idx) => &idx.media_type,
            Self::Manifest(m) => &m.media_type,
        }
    }

    /// 是否为 Image Index
    pub fn is_index(&self) -> bool {
        matches!(self, Self::Index(_))
    }

    /// 是否为 Image Manifest
    pub fn is_manifest(&self) -> bool {
        matches!(self, Self::Manifest(_))
    }

    /// 提取为 Image Index 引用
    pub fn as_index(&self) -> Option<&OciImageIndex> {
        match self {
            Self::Index(idx) => Some(idx),
            Self::Manifest(_) => None,
        }
    }

    /// 提取为 Image Manifest 引用
    pub fn as_manifest(&self) -> Option<&OciImageManifest> {
        match self {
            Self::Index(_) => None,
            Self::Manifest(m) => Some(m),
        }
    }

    pub fn validate_for(&self, limits: &OciReadLimits, target: &str) -> Result<(), OciError> {
        match self {
            Self::Index(index) => index.validate_for(limits, target),
            Self::Manifest(manifest) => manifest.validate_for(limits, target),
        }
    }
}

/// 构造全局聚合 Image Index
pub fn build_image_index(
    manifest_descriptors: Vec<OciDescriptor>,
    description: &str,
) -> OciImageIndex {
    let mut annotations = HashMap::new();
    annotations.insert(
        "org.opencontainers.image.created".to_string(),
        timestamp::seconds_z(UtcDateTime::now()),
    );
    annotations.insert(
        "org.opencontainers.image.description".to_string(),
        description.to_string(),
    );

    OciImageIndex {
        schema_version: 2,
        media_type: OCI_IMAGE_INDEX_MEDIA_TYPE.to_string(),
        manifests: manifest_descriptors,
        annotations: Some(annotations),
    }
}
