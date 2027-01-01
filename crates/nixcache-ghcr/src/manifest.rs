use crate::error::descriptor_error;
use crate::error::oci_error;
use crate::{OciTag, error::DescriptorError};
use error2::prelude::*;
use nixcache_core::error::core_error;
use nixcache_core::widen;
use std::collections::{BTreeMap, HashSet};

use nixcache_core::{SystemArch, TypeError, timestamp};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use time::UtcDateTime;

use crate::{error::OciError, integrity::ContentDigest, limits::OciReadLimits};

pub const OCI_IMAGE_MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
pub const OCI_IMAGE_INDEX_MEDIA_TYPE: &str = "application/vnd.oci.image.index.v1+json";
pub const OCI_IMAGE_CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.image.config.v1+json";
pub(crate) const NAR_MEDIA_TYPE: &str = "application/vnd.nixcache.nar.v1";

/// 初始化私有缓存包时写入的固定标记。
pub const INITIAL_MARKER: OciTag = OciTag::literal("nixcache-initialized");

/// OCI 空配置 Blob Sha256 散列常量 ("{}" 的 sha256 结果)
pub const EMPTY_CONFIG_DIGEST: &str =
    "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
/// OCI 空配置 Blob 大小 (2 字节)
pub const EMPTY_CONFIG_SIZE: u64 = 2;

/// 强类型 OCI NixCache Layer 媒体类型 (Schema v10)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheLayerMediaType {
    RootIndexV10Zstd,
    ShardDataV10Zstd,
}

impl CacheLayerMediaType {
    pub const ROOT_INDEX_V10_ZSTD: &'static str = "application/vnd.nix.cache.root.v10+msgpack+zstd";
    pub const SHARD_DATA_V10_ZSTD: &'static str =
        "application/vnd.nix.cache.shard.v10+msgpack+zstd";

    /// 从媒体类型字符串严格解析
    /// `None` 表示不是已知的缓存层媒体类型，调用方还需识别其他媒体类型。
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

/// OCI 平台必须能映射到项目已支持的 Nix 平台。
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
#[serde(try_from = "PlatformFields")]
#[must_use]
pub struct OciPlatform {
    architecture: String,
    os: String,
    #[serde(rename = "os.features")]
    os_features: Vec<String>,
    variant: Option<String>,
    #[serde(skip)]
    system: SystemArch,
}

#[derive(Deserialize)]
struct PlatformFields {
    architecture: String,
    os: String,
    variant: Option<String>,
    #[serde(default, rename = "os.features")]
    os_features: Vec<String>,
}

impl TryFrom<PlatformFields> for OciPlatform {
    type Error = TypeError;
    fn try_from(fields: PlatformFields) -> Result<Self, Self::Error> {
        let system =
            SystemArch::from_oci(&fields.os, &fields.architecture, fields.variant.as_deref())
                .attach()?;
        Ok(Self {
            system,
            architecture: fields.architecture,
            os: fields.os,
            os_features: fields.os_features,
            variant: fields.variant,
        })
    }
}

impl OciPlatform {
    pub fn from_system(system: &SystemArch) -> Self {
        let (os, arch, variant) = system.to_oci_platform_tuple();
        Self {
            os: os.to_string(),
            architecture: arch.to_string(),
            variant: variant.map(str::to_string),
            os_features: Vec::new(),
            system: *system,
        }
    }

    pub fn to_system(&self) -> SystemArch {
        self.system
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalMediaType(String);

/// OCI 允许其他媒体类型。仅已识别的层可用于生产索引、流式读取和回收。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum DescriptorMediaType {
    Image,
    Config,
    Nar,
    Empty,
    Ledger,
    Cache(CacheLayerMediaType),
    External(ExternalMediaType),
}

impl DescriptorMediaType {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Image => OCI_IMAGE_MANIFEST_MEDIA_TYPE,
            Self::Config => OCI_IMAGE_CONFIG_MEDIA_TYPE,
            Self::Nar => NAR_MEDIA_TYPE,
            Self::Empty => "application/vnd.nixcache.empty.v1+json",
            Self::Ledger => "application/vnd.nixcache.upload-ledger.v3+msgpack+zstd",
            Self::Cache(media) => media.as_str(),
            Self::External(raw) => &raw.0,
        }
    }
}

impl TryFrom<String> for DescriptorMediaType {
    type Error = DescriptorError;
    fn try_from(raw: String) -> Result<Self, Self::Error> {
        if raw.trim().is_empty() {
            return descriptor_error::MediaType2.fail();
        }
        for media in [
            Self::Image,
            Self::Config,
            Self::Nar,
            Self::Empty,
            Self::Ledger,
        ] {
            if raw == media.as_str() {
                return Ok(media);
            }
        }
        Ok(match CacheLayerMediaType::parse(&raw) {
            Some(layer) => Self::Cache(layer),
            None => Self::External(ExternalMediaType(raw)),
        })
    }
}

impl Serialize for DescriptorMediaType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

fn schema<'de, D: Deserializer<'de>>(de: D) -> Result<u32, D::Error> {
    // OCI image-spec 的 image manifest 和 index 均固定使用 schemaVersion 2。
    let value = u32::deserialize(de)?;
    if value != 2 {
        return Err(D::Error::custom("OCI schemaVersion 必须为 2"));
    }
    Ok(value)
}

fn index_type<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let value = String::deserialize(de)?;
    if value != OCI_IMAGE_INDEX_MEDIA_TYPE {
        return Err(D::Error::custom(descriptor_error::IndexType2.build()));
    }
    Ok(value)
}
fn manifest_type<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let value = String::deserialize(de)?;
    if value != OCI_IMAGE_MANIFEST_MEDIA_TYPE {
        return Err(D::Error::custom(descriptor_error::ManifestType2.build()));
    }
    Ok(value)
}

/// 强类型 OCI 内容描述符 (Content Descriptor，支持 Image Index 平台路由)
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct OciDescriptor {
    #[serde(rename = "mediaType")]
    pub media_type: DescriptorMediaType,
    pub digest: ContentDigest,
    pub size: u64,
    pub platform: Option<OciPlatform>,
    pub annotations: Option<BTreeMap<String, String>>,
}

impl OciDescriptor {
    pub fn validate_for(&self, target: &str, max_size: u64) -> Result<(), OciError> {
        if self.size > max_size {
            return oci_error::SizeLimitExceeded2 {
                target: target.to_string(),
                limit: max_size,
                actual: self.size,
            }
            .fail();
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct IndexFields {
    #[serde(rename = "schemaVersion", deserialize_with = "schema")]
    schema_version: u32,
    #[serde(rename = "mediaType", deserialize_with = "index_type")]
    media_type: String,
    manifests: Vec<OciDescriptor>,
    annotations: Option<BTreeMap<String, String>>,
}

/// 所有子清单都具有唯一且一致的平台。构造和反序列化共用同一个入口。
///
/// ~~~compile_fail
/// use nixcache_ghcr::{OciDescriptor, OciImageIndex};
/// fn inject(index: &mut OciImageIndex, child: OciDescriptor) { index.manifests.push(child); }
/// ~~~
#[must_use]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(try_from = "IndexFields", rename_all = "camelCase")]
pub struct OciImageIndex {
    schema_version: u32,
    media_type: String,
    manifests: Vec<OciDescriptor>,
    annotations: Option<BTreeMap<String, String>>,
}

impl TryFrom<IndexFields> for OciImageIndex {
    type Error = OciError;
    fn try_from(raw: IndexFields) -> Result<Self, Self::Error> {
        let mut systems = HashSet::new();
        for descriptor in &raw.manifests {
            if descriptor.media_type != DescriptorMediaType::Image {
                return Err(descriptor_error::ChildType2 {
                    digest: descriptor.digest.clone(),
                }
                .build()
                .context(oci_error::InvalidDescriptor2));
            }
            let platform = descriptor.platform.as_ref().map(OciPlatform::to_system);
            let annotation = descriptor
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get("org.nixos.nixcache.system"))
                .map(|name| SystemArch::parse_strict(name).attach())
                .transpose()
                .context(core_error::Type2)
                .context(oci_error::Core2)?;
            if matches!((platform, annotation), (Some(a), Some(b)) if a != b) {
                return Err(descriptor_error::Conflict2 {
                    digest: descriptor.digest.clone(),
                }
                .build()
                .context(oci_error::InvalidDescriptor2));
            }
            let system = platform
                .or(annotation)
                .ok_or_else(|| {
                    descriptor_error::NoPlatform2 {
                        digest: descriptor.digest.clone(),
                    }
                    .build()
                })
                .context(oci_error::InvalidDescriptor2)?;
            if !systems.insert(system) {
                return Err(descriptor_error::DuplicatePlatform2 {
                    digest: descriptor.digest.clone(),
                }
                .build()
                .context(oci_error::InvalidDescriptor2));
            }
        }
        Ok(Self {
            schema_version: raw.schema_version,
            media_type: raw.media_type,
            manifests: raw.manifests,
            annotations: raw.annotations,
        })
    }
}

impl OciImageIndex {
    pub fn manifests(&self) -> &[OciDescriptor] {
        &self.manifests
    }

    /// 序列化为 JSON 字符串
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    pub fn validate_for(&self, limits: &OciReadLimits, target: &str) -> Result<(), OciError> {
        if widen(self.manifests.len()) > limits.max_image_index_descriptors() {
            return oci_error::SizeLimitExceeded2 {
                target: target.to_string(),
                limit: limits.max_image_index_descriptors(),
                actual: widen(self.manifests.len()),
            }
            .fail();
        }
        for descriptor in &self.manifests {
            descriptor
                .validate_for(target, limits.max_manifest_bytes())
                .attach()?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct ImageFields {
    #[serde(rename = "schemaVersion", deserialize_with = "schema")]
    schema_version: u32,
    #[serde(rename = "mediaType", deserialize_with = "manifest_type")]
    media_type: String,
    config: OciDescriptor,
    layers: Vec<OciDescriptor>,
    annotations: Option<BTreeMap<String, String>>,
}

/// OCI 允许扩展字段，缓存层限额由发起操作的客户端决定。
#[must_use]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(try_from = "ImageFields", rename_all = "camelCase")]
pub struct OciImageManifest {
    schema_version: u32,
    media_type: String,
    config: OciDescriptor,
    layers: Vec<OciDescriptor>,
    annotations: Option<BTreeMap<String, String>>,
}

impl TryFrom<ImageFields> for OciImageManifest {
    type Error = DescriptorError;
    fn try_from(raw: ImageFields) -> Result<Self, Self::Error> {
        if raw.config.media_type != DescriptorMediaType::Config {
            return descriptor_error::ConfigType2.fail();
        }
        Ok(Self {
            schema_version: raw.schema_version,
            media_type: raw.media_type,
            config: raw.config,
            layers: raw.layers,
            annotations: raw.annotations,
        })
    }
}

impl OciImageManifest {
    pub fn config(&self) -> &OciDescriptor {
        &self.config
    }
    pub fn layers(&self) -> &[OciDescriptor] {
        &self.layers
    }
    /// `None` 表示清单没有附加注解，是否需要它由具体清单协议规定。
    pub fn annotations(&self) -> Option<&BTreeMap<String, String>> {
        self.annotations.as_ref()
    }

    pub(crate) fn managed(
        layers: Vec<OciDescriptor>,
        annotations: BTreeMap<String, String>,
    ) -> Self {
        Self {
            schema_version: 2,
            media_type: OCI_IMAGE_MANIFEST_MEDIA_TYPE.into(),
            config: OciDescriptor {
                media_type: DescriptorMediaType::Config,
                digest: ContentDigest::from_bytes(b"{}"),
                size: EMPTY_CONFIG_SIZE,
                platform: None,
                annotations: None,
            },
            layers,
            annotations: Some(annotations),
        }
    }

    pub(crate) fn annotate(&mut self, key: &str, value: String) {
        self.annotations
            .get_or_insert_default()
            .insert(key.to_owned(), value);
    }

    /// 序列化为 JSON 字符串
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    pub fn validate_for(&self, limits: &OciReadLimits, target: &str) -> Result<(), OciError> {
        // 生产清单引用根、账本和所有非空分片。其余受控清单仍只能指向唯一一层。
        let max_layers = if self.layers.first().is_some_and(|layer| {
            layer.media_type == DescriptorMediaType::Cache(CacheLayerMediaType::RootIndexV10Zstd)
        }) {
            limits.max_manifest_layers()
        } else {
            limits.max_manifest_layers().min(1)
        };
        if widen(self.layers.len()) > max_layers {
            return oci_error::SizeLimitExceeded2 {
                target: target.to_string(),
                limit: max_layers,
                actual: widen(self.layers.len()),
            }
            .fail();
        }
        self.config
            .validate_for(target, limits.max_buffered_blob_bytes())
            .attach()?;
        for layer in &self.layers {
            // NAR 清单只描述流式归档；其声明大小不能套用内存元数据的上限。
            let max_size = if layer.media_type == DescriptorMediaType::Nar {
                limits.max_streamed_blob_bytes()
            } else {
                limits.max_buffered_blob_bytes()
            };
            layer.validate_for(target, max_size).attach()?;
        }
        Ok(())
    }

    /// 路径清单的摘要覆盖紧凑 JSON。结构字段按键名排序，自由注解使用有序映射。
    pub(crate) fn canonical_json(&self) -> Result<String, serde_json::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Descriptor<'a> {
            annotations: &'a Option<BTreeMap<String, String>>,
            digest: &'a ContentDigest,
            media_type: &'a DescriptorMediaType,
            platform: &'a Option<OciPlatform>,
            size: u64,
        }
        impl<'a> From<&'a OciDescriptor> for Descriptor<'a> {
            fn from(raw: &'a OciDescriptor) -> Self {
                Self {
                    annotations: &raw.annotations,
                    digest: &raw.digest,
                    media_type: &raw.media_type,
                    platform: &raw.platform,
                    size: raw.size,
                }
            }
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Manifest<'a> {
            annotations: &'a Option<BTreeMap<String, String>>,
            config: Descriptor<'a>,
            layers: Vec<Descriptor<'a>>,
            media_type: &'a str,
            schema_version: u32,
        }
        serde_json::to_string(&Manifest {
            annotations: &self.annotations,
            config: (&self.config).into(),
            layers: self.layers.iter().map(Descriptor::from).collect(),
            media_type: &self.media_type,
            schema_version: self.schema_version,
        })
    }

    /// 提取第一层 Layer 的 Digest
    /// `None` 表示清单没有第一层，要求正文的读取方会拒绝该清单。
    pub fn first_layer_digest(&self) -> Option<&ContentDigest> {
        self.layers.first().map(|l| &l.digest)
    }
}

/// 强类型 OCI 产物清单枚举 (完整支持 Image Index 与 Image Manifest)
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(untagged)]
#[must_use]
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
    /// `None` 表示当前对象是单个清单，不能取得索引视图。
    pub fn as_index(&self) -> Option<&OciImageIndex> {
        match self {
            Self::Index(idx) => Some(idx),
            Self::Manifest(_) => None,
        }
    }

    /// 提取为 Image Manifest 引用
    /// `None` 表示当前对象是索引，不能取得单个清单视图。
    pub fn as_manifest(&self) -> Option<&OciImageManifest> {
        match self {
            Self::Index(_) => None,
            Self::Manifest(m) => Some(m),
        }
    }

    pub fn validate_for(&self, limits: &OciReadLimits, target: &str) -> Result<(), OciError> {
        match self {
            Self::Index(index) => index.validate_for(limits, target).attach(),
            Self::Manifest(manifest) => manifest.validate_for(limits, target).attach(),
        }
    }
}

/// 构造全局聚合 Image Index
pub fn build_image_index(
    manifest_descriptors: Vec<OciDescriptor>,
    description: &str,
) -> Result<OciImageIndex, OciError> {
    let mut annotations = BTreeMap::new();
    annotations.insert(
        "org.opencontainers.image.created".to_string(),
        timestamp::seconds_z(UtcDateTime::now()),
    );
    annotations.insert(
        "org.opencontainers.image.description".to_string(),
        description.to_string(),
    );

    OciImageIndex::try_from(IndexFields {
        schema_version: 2,
        media_type: OCI_IMAGE_INDEX_MEDIA_TYPE.to_string(),
        manifests: manifest_descriptors,
        annotations: Some(annotations),
    })
    .attach()
}
