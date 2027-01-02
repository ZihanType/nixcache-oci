use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet},
    env, fmt,
    num::{NonZeroU64, NonZeroUsize},
    ops::Deref,
    str::FromStr,
};

use error2::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as DeError};
use strum::{EnumIter, IntoEnumIterator, VariantArray};
use time::UtcDateTime;

use crate::{
    Compression, ContentAddress, ContentFingerprint, DerivationName, EntryError, IndexError,
    NixHash, NixSignature, OriginMetadata, PublicKey, ReceiptError, RegistryHost, Repository,
    ShardBlobDigest, ShardError, ShardId, ShardMerkleHash, StoreBasename, StorePath, Timestamp,
    error::{
        CoreError, LimitTarget, TypeError, checked, core_error, entry_error, index_error,
        receipt_error, shard_error, type_error,
    },
    maps::unique_hash,
    sharding::{
        calculate_shard_id, compute_merkle_root, compute_shard_merkle_hash, shard_id_to_prefix,
    },
    signature::fingerprint,
    widen,
};

// 只提供字段的不可变借用。构造、反序列化和受控修改均须通过相同的约束。
macro_rules! readonly {
    ($name:ident, $fields:ident) => {
        #[derive(Serialize, Clone, Debug, PartialEq, Eq)]
        #[serde(transparent)]
        #[must_use]
        pub struct $name($fields);

        impl Deref for $name {
            type Target = $fields;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }
    };
}

pub const SCHEMA_VERSION_V10: u32 = 10;
pub const RECEIPT_VERSION: u32 = 10;
/// v10 使用 StoreHash 的首个 Nix Base32 字符定位分片。
pub const NUM_SHARDS: usize = 32;

pub trait IndexValidationLimits {
    fn max_shard_entries(&self) -> u64;
    fn max_uncompressed_bytes(&self) -> u64;
    fn max_nar_size(&self) -> u64;
}

/// Nix 32 字符 Base32 散列值 (例如: `s66mzxpvicwk07gjbjfw9izjfa797vsw`)
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[must_use]
pub struct StoreHash(String);

impl StoreHash {
    pub fn parse(s: &str) -> Result<Self, TypeError> {
        if s.len() != 32 {
            return type_error::StoreHashInvalidLength2 { actual: s.len() }.fail();
        }
        for (index, c) in s.chars().enumerate() {
            if !matches!(c, '0'..='9' | 'a'..='d' | 'f'..='n' | 'p'..='s' | 'v'..='z') {
                return type_error::StoreHashInvalidChar2 { char: c, index }.fail();
            }
        }
        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }

    pub fn shard_id(&self) -> ShardId {
        calculate_shard_id(self)
    }
}

impl Deref for StoreHash {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for StoreHash {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for StoreHash {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StoreHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for StoreHash {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).attach()
    }
}

impl TryFrom<&str> for StoreHash {
    type Error = TypeError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::parse(s).attach()
    }
}

impl TryFrom<String> for StoreHash {
    type Error = TypeError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s).attach()
    }
}

impl Serialize for StoreHash {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for StoreHash {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(DeError::custom)
    }
}

/// OCI 内容寻址散列值 (例如: `sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0`)
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[must_use]
pub struct NarDigest(String);

impl NarDigest {
    pub fn parse(s: &str) -> Result<Self, TypeError> {
        let Some((algo, hex)) = s.split_once(':') else {
            return type_error::NarDigestMissingPrefix2 { raw: s.to_string() }.fail();
        };
        if algo != "sha256" {
            return type_error::NarDigestInvalidAlgorithm2 {
                algorithm: algo.to_string(),
            }
            .fail();
        }
        if hex.len() != 64 {
            return type_error::NarDigestInvalidHexLength2 { actual: hex.len() }.fail();
        }
        for (index, c) in hex.chars().enumerate() {
            if !c.is_ascii_hexdigit() {
                return type_error::NarDigestInvalidHexChar2 { char: c, index }.fail();
            }
        }
        Ok(Self(format!("sha256:{}", hex.to_ascii_lowercase())))
    }

    pub fn new_sha256(hex: &str) -> Result<Self, TypeError> {
        Self::parse(&format!("sha256:{}", hex)).attach()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl Deref for NarDigest {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for NarDigest {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for NarDigest {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NarDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for NarDigest {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).attach()
    }
}

impl TryFrom<&str> for NarDigest {
    type Error = TypeError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::parse(s).attach()
    }
}

impl TryFrom<String> for NarDigest {
    type Error = TypeError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s).attach()
    }
}

impl Serialize for NarDigest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for NarDigest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(DeError::custom)
    }
}

/// 系统架构强类型
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, EnumIter, VariantArray)]
#[must_use]
pub enum SystemArch {
    X86_64Linux,
    Aarch64Linux,
    X86_64Darwin,
    Aarch64Darwin,
    I686Linux,
    Armv7lLinux,
    Armv6lLinux,
    Riscv64Linux,
    Aarch64Freebsd,
    X86_64Freebsd,
    I686Freebsd,
    X86_64Netbsd,
    X86_64Openbsd,
    Mips64elLinux,
    Powerpc64leLinux,
    S390xLinux,
    Wasm32Wasi,
}

impl SystemArch {
    /// 所有支持的系统架构静态变体列表
    pub const VARIANTS: &'static [Self] = <Self as VariantArray>::VARIANTS;

    pub fn all() -> impl Iterator<Item = Self> {
        <Self as IntoEnumIterator>::iter()
    }

    /// 获取 Nix 标准架构字符串
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::X86_64Linux => "x86_64-linux",
            Self::Aarch64Linux => "aarch64-linux",
            Self::X86_64Darwin => "x86_64-darwin",
            Self::Aarch64Darwin => "aarch64-darwin",
            Self::I686Linux => "i686-linux",
            Self::Armv7lLinux => "armv7l-linux",
            Self::Armv6lLinux => "armv6l-linux",
            Self::Riscv64Linux => "riscv64-linux",
            Self::Aarch64Freebsd => "aarch64-freebsd",
            Self::X86_64Freebsd => "x86_64-freebsd",
            Self::I686Freebsd => "i686-freebsd",
            Self::X86_64Netbsd => "x86_64-netbsd",
            Self::X86_64Openbsd => "x86_64-openbsd",
            Self::Mips64elLinux => "mips64el-linux",
            Self::Powerpc64leLinux => "powerpc64le-linux",
            Self::S390xLinux => "s390x-linux",
            Self::Wasm32Wasi => "wasm32-wasi",
        }
    }

    /// 转换为 OCI Platform 标准元组 (os, architecture, optional variant)
    pub const fn to_oci_platform_tuple(
        &self,
    ) -> (&'static str, &'static str, Option<&'static str>) {
        match self {
            Self::X86_64Linux => ("linux", "amd64", None),
            Self::Aarch64Linux => ("linux", "arm64", None),
            Self::X86_64Darwin => ("darwin", "amd64", None),
            Self::Aarch64Darwin => ("darwin", "arm64", None),
            Self::I686Linux => ("linux", "386", None),
            Self::Armv7lLinux => ("linux", "arm", Some("v7")),
            Self::Armv6lLinux => ("linux", "arm", Some("v6")),
            Self::Riscv64Linux => ("linux", "riscv64", None),
            Self::Aarch64Freebsd => ("freebsd", "arm64", None),
            Self::X86_64Freebsd => ("freebsd", "amd64", None),
            Self::I686Freebsd => ("freebsd", "386", None),
            Self::X86_64Netbsd => ("netbsd", "amd64", None),
            Self::X86_64Openbsd => ("openbsd", "amd64", None),
            Self::Mips64elLinux => ("linux", "mips64le", None),
            Self::Powerpc64leLinux => ("linux", "ppc64le", None),
            Self::S390xLinux => ("linux", "s390x", None),
            Self::Wasm32Wasi => ("wasip1", "wasm", None),
        }
    }

    /// 从 OCI Platform 属性构建 SystemArch
    pub fn from_oci(
        os: &str,
        architecture: &str,
        variant: Option<&str>,
    ) -> Result<Self, TypeError> {
        let os = os.to_ascii_lowercase();
        let arch = architecture.to_ascii_lowercase();
        let variant = variant.map(|v| v.to_ascii_lowercase());

        Ok(match (os.as_str(), arch.as_str(), variant.as_deref()) {
            ("linux", "amd64" | "x86_64", None | Some("v1" | "v2" | "v3" | "v4")) => {
                Self::X86_64Linux
            }
            ("linux", "arm64" | "aarch64", None | Some("v8")) => Self::Aarch64Linux,
            ("darwin", "amd64" | "x86_64", None | Some("v1" | "v2" | "v3" | "v4")) => {
                Self::X86_64Darwin
            }
            ("darwin", "arm64" | "aarch64", None | Some("v8")) => Self::Aarch64Darwin,
            ("linux", "386" | "i686" | "i386", None) => Self::I686Linux,
            ("linux", "arm", Some("v7") | Some("7"))
            | ("linux", "armv7l", None | Some("v7" | "7")) => Self::Armv7lLinux,
            ("linux", "arm", Some("v6") | Some("6"))
            | ("linux", "armv6l", None | Some("v6" | "6")) => Self::Armv6lLinux,
            ("linux", "riscv64", None) => Self::Riscv64Linux,
            ("freebsd", "arm64" | "aarch64", None | Some("v8")) => Self::Aarch64Freebsd,
            ("freebsd", "amd64" | "x86_64", None | Some("v1" | "v2" | "v3" | "v4")) => {
                Self::X86_64Freebsd
            }
            ("freebsd", "386" | "i686" | "i386", None) => Self::I686Freebsd,
            ("netbsd", "amd64" | "x86_64", None | Some("v1" | "v2" | "v3" | "v4")) => {
                Self::X86_64Netbsd
            }
            ("openbsd", "amd64" | "x86_64", None | Some("v1" | "v2" | "v3" | "v4")) => {
                Self::X86_64Openbsd
            }
            ("linux", "mips64le" | "mips64el", None) => Self::Mips64elLinux,
            ("linux", "ppc64le" | "powerpc64le", None) => Self::Powerpc64leLinux,
            ("linux", "s390x", None) => Self::S390xLinux,
            ("wasi" | "wasip1", "wasm" | "wasm32", None) => Self::Wasm32Wasi,
            _ => {
                return type_error::UnknownSystemArch2 {
                    raw: format!("{os}/{arch}/{variant:?}"),
                }
                .fail();
            }
        })
    }

    /// Rust 用 macos，OCI 使用 darwin。未识别的平台不能进入发布流程。
    pub fn detect_current() -> Result<Self, TypeError> {
        Self::from_oci(
            normalize_runtime_os(env::consts::OS),
            env::consts::ARCH,
            None,
        )
        .attach()
    }

    pub fn parse_strict(s: &str) -> Result<Self, TypeError> {
        Self::all()
            .find(|arch| arch.as_str() == s)
            .ok_or_else(|| type_error::UnknownSystemArch2 { raw: s.to_owned() }.build())
    }
}

fn normalize_runtime_os(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        os => os,
    }
}

impl fmt::Display for SystemArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for SystemArch {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_strict(s).attach()
    }
}

impl TryFrom<&str> for SystemArch {
    type Error = TypeError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::parse_strict(s).attach()
    }
}

impl TryFrom<String> for SystemArch {
    type Error = TypeError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse_strict(&s).attach()
    }
}

impl Serialize for SystemArch {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SystemArch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::try_from(s).map_err(DeError::custom)
    }
}

pub fn parse_store_hash_from_path(value: &str) -> Result<StoreHash, TypeError> {
    Ok(StorePath::parse(value).attach()?.hash().clone())
}

/// Nix 归档的单个文件名。代理可以转发的子集由下载路由确定。
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct NarBasename(String);

impl NarBasename {
    pub fn is_private_for(&self, hash: &StoreHash) -> bool {
        self.strip_suffix(".nar.zst") == Some(hash.as_str())
    }
}

impl TryFrom<String> for NarBasename {
    type Error = TypeError;

    fn try_from(value: String) -> Result<Self, TypeError> {
        if value.is_empty()
            || value == "."
            || value == ".."
            || value.contains("..")
            || value.contains('/')
            || value.contains('\\')
            || value.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return type_error::InvalidNarBasename2 { raw: value }.fail();
        }
        Ok(Self(value))
    }
}

impl FromStr for NarBasename {
    type Err = TypeError;

    fn from_str(value: &str) -> Result<Self, TypeError> {
        Self::try_from(value.to_owned()).attach()
    }
}

impl Deref for NarBasename {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NarBasename {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

readonly!(NarInfoMeta, NarInfoFields);

/// 构造输入的每个字段均有明确的业务类型，跨字段关系在组装时检查。
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct NarInfoFields {
    pub store_path: StorePath,
    pub nar_basename: NarBasename,
    pub compression: Option<Compression>,
    pub file_hash: Option<NixHash>,
    pub file_size: Option<NonZeroU64>,
    pub nar_hash: NixHash,
    pub references: Vec<StoreBasename>,
    pub deriver: Option<DerivationName>,
    pub signatures: Vec<NixSignature>,
    pub ca: Option<ContentAddress>,
}

impl NarInfoFields {
    pub fn new(store_path: StorePath, nar_basename: NarBasename, nar_hash: NixHash) -> Self {
        Self {
            store_path,
            nar_basename,
            nar_hash,
            compression: None,
            file_hash: None,
            file_size: None,
            references: Vec::new(),
            deriver: None,
            signatures: Vec::new(),
            ca: None,
        }
    }
}

impl From<NarInfoFields> for NarInfoMeta {
    fn from(fields: NarInfoFields) -> Self {
        Self(fields)
    }
}

impl NarInfoMeta {
    pub fn store_hash(&self) -> &StoreHash {
        self.store_path.hash()
    }

    pub fn reference_hashes(&self) -> Vec<StoreHash> {
        self.references.iter().map(|r| r.hash().clone()).collect()
    }

    /// 渲染为标准 Nix .narinfo 文本
    pub fn render(&self, nar_size: NonZeroU64) -> String {
        let mut lines = Vec::with_capacity(12);
        lines.push(format!("StorePath: {}", self.store_path));
        lines.push(format!("URL: nar/{}", self.nar_basename));

        if let Some(ref comp) = self.compression {
            lines.push(format!("Compression: {}", comp));
        }
        if let Some(ref fh) = self.file_hash {
            lines.push(format!("FileHash: {}", fh));
        }
        if let Some(fs) = self.file_size {
            lines.push(format!("FileSize: {}", fs));
        }

        lines.push(format!("NarHash: {}", self.nar_hash));
        lines.push(format!("NarSize: {}", nar_size));

        if !self.references.is_empty() {
            lines.push(format!(
                "References: {}",
                self.references
                    .iter()
                    .map(StoreBasename::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
        if let Some(ref drv) = self.deriver {
            lines.push(format!("Deriver: {}", drv));
        }
        for sig in &self.signatures {
            lines.push(format!("Sig: {}", sig));
        }
        if let Some(ref ca) = self.ca {
            lines.push(format!("CA: {}", ca));
        }

        lines.push(String::new());
        lines.join("\n")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NarInfoMetaWire {
    store_path: StorePath,
    nar_basename: NarBasename,
    #[serde(deserialize_with = "explicit_option")]
    compression: Option<String>,
    #[serde(deserialize_with = "explicit_option")]
    file_hash: Option<NixHash>,
    #[serde(deserialize_with = "explicit_option")]
    file_size: Option<NonZeroU64>,
    nar_hash: NixHash,
    references: Vec<String>,
    #[serde(deserialize_with = "explicit_option")]
    deriver: Option<String>,
    signatures: Vec<NixSignature>,
    #[serde(deserialize_with = "explicit_option")]
    ca: Option<ContentAddress>,
}

impl<'de> Deserialize<'de> for NarInfoMeta {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = NarInfoMetaWire::deserialize(deserializer)?;
        Ok(Self(NarInfoFields {
            store_path: wire.store_path,
            nar_basename: wire.nar_basename,
            compression: wire
                .compression
                .as_deref()
                .map(Compression::parse)
                .transpose()
                .map_err(DeError::custom)?
                .flatten(),
            file_hash: wire.file_hash,
            file_size: wire.file_size,
            nar_hash: wire.nar_hash,
            references: wire
                .references
                .iter()
                .map(|s| StoreBasename::from_reference(s).attach())
                .collect::<Result<_, _>>()
                .map_err(DeError::custom)?,
            deriver: wire
                .deriver
                .as_deref()
                .map(DerivationName::from_reference)
                .transpose()
                .map_err(DeError::custom)?,
            signatures: wire.signatures,
            ca: wire.ca,
        }))
    }
}

// 调用显式反序列化函数让 Serde 区分缺字段和显式 null。
fn explicit_option<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

pub(crate) fn omitted_only<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

readonly!(PathManifest, ManifestFields);

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ManifestFields {
    pub digest: NarDigest,
    pub binding: NixSignature,
}

impl PathManifest {
    pub fn try_new(digest: NarDigest, binding: String) -> Result<Self, CoreError> {
        let binding = NixSignature::try_from(binding).map_err(|source| {
            source
                .context(entry_error::Binding2)
                .context(core_error::InvalidEntry2)
        })?;
        Ok(Self(ManifestFields { digest, binding }))
    }
}

impl<'de> Deserialize<'de> for PathManifest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            digest: NarDigest,
            binding: String,
        }
        let Wire { digest, binding } = Wire::deserialize(deserializer)?;
        Self::try_new(digest, binding).map_err(DeError::custom)
    }
}

/// 协议版本只存在于编解码边界，不允许草稿更改版本。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Version<const EXPECTED: u32>;
impl<const V: u32> Serialize for Version<V> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u32(V)
    }
}
impl<'de, const V: u32> Deserialize<'de> for Version<V> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let actual = u32::deserialize(d)?;
        if actual != V {
            return Err(DeError::custom(format!("版本 {actual} 与要求的 {V} 不符")));
        }
        Ok(Self)
    }
}

readonly!(IndexEntry, EntryData);

#[derive(Clone, Debug, PartialEq, Eq)]
enum EntrySource {
    Built {
        system: SystemArch,
        origin: OriginMetadata,
    },
    Recovered,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryData {
    pub manifest: Option<PathManifest>,
    source: EntrySource,
    pub narinfo_meta: NarInfoMeta,
    pub nar_digest: NarDigest,
    pub nar_size: NonZeroU64,
    pub added: Timestamp,
}

impl EntryData {
    pub fn name(&self) -> &str {
        self.narinfo_meta.store_path.name()
    }

    /// `None` 表示从受控清单恢复，无法确定原平台。
    pub fn system(&self) -> Option<SystemArch> {
        match self.source {
            EntrySource::Built { system, .. } => Some(system),
            EntrySource::Recovered => None,
        }
    }

    /// `None` 表示清单不含原作业信息。
    pub fn origin(&self) -> Option<&OriginMetadata> {
        match &self.source {
            EntrySource::Built { origin, .. } => Some(origin),
            EntrySource::Recovered => None,
        }
    }
}

impl Serialize for EntryData {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut fields =
            s.serialize_struct("IndexEntry", if self.manifest.is_some() { 8 } else { 7 })?;
        if let Some(manifest) = &self.manifest {
            fields.serialize_field("manifest", manifest)?;
        }
        fields.serialize_field("name", self.name())?;
        fields.serialize_field("system", &self.system())?;
        fields.serialize_field("narinfo_meta", &self.narinfo_meta)?;
        fields.serialize_field("nar_digest", &self.nar_digest)?;
        fields.serialize_field("nar_size", &self.nar_size)?;
        fields.serialize_field("added", &self.added)?;
        fields.serialize_field("origin", &self.origin())?;
        fields.end()
    }
}

impl From<&IndexEntry> for IndexEntryFields {
    fn from(entry: &IndexEntry) -> Self {
        Self {
            manifest: entry.manifest.clone(),
            name: entry.name().to_owned(),
            system: entry.system(),
            origin: entry.origin().cloned(),
            narinfo_meta: entry.narinfo_meta.clone(),
            nar_digest: entry.nar_digest.clone(),
            nar_size: entry.nar_size,
            added: entry.added.clone(),
        }
    }
}

/// 索引条目构造输入。仅通过校验后可参与分片或回执。
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct IndexEntryFields {
    /// 未上传的候选尚无路径清单。生产索引必须核验此字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<PathManifest>,
    pub name: String,
    pub system: Option<SystemArch>,
    /// 强类型结构化 NarInfo 元数据
    pub narinfo_meta: NarInfoMeta,
    pub nar_digest: NarDigest,
    pub nar_size: NonZeroU64,
    pub added: Timestamp,
    pub origin: Option<OriginMetadata>,
}

impl TryFrom<IndexEntryFields> for IndexEntry {
    type Error = CoreError;

    fn try_from(fields: IndexEntryFields) -> Result<Self, Self::Error> {
        let invalid = |details: EntryError| details.context(core_error::InvalidEntry2);
        let path = &fields.narinfo_meta.store_path;
        if fields.name != path.name() {
            return Err(invalid(
                entry_error::Name2 {
                    name: fields.name,
                    path: Box::new(path.clone()),
                }
                .build(),
            ));
        }
        let source = match (fields.system, fields.origin) {
            (Some(system), Some(origin)) => EntrySource::Built { system, origin },
            (None, None) if fields.manifest.is_some() => EntrySource::Recovered,
            _ => return Err(invalid(entry_error::MissingSystem2.build())),
        };
        Ok(Self(EntryData {
            source,
            manifest: fields.manifest,
            narinfo_meta: fields.narinfo_meta,
            nar_digest: fields.nar_digest,
            nar_size: fields.nar_size,
            added: fields.added,
        }))
    }
}

impl IndexEntry {
    pub fn content(&self) -> ContentFingerprint {
        let meta = &self.narinfo_meta;
        ContentFingerprint::new(
            &meta.store_path,
            &meta.nar_hash,
            self.nar_size,
            &meta.references,
        )
    }

    /// 只计算原始内容指纹。用于比较已验签的索引条目，不能据此推断签名有效。
    pub fn fingerprint(&self) -> String {
        let meta = &self.narinfo_meta;
        fingerprint(
            &meta.store_path,
            &meta.nar_hash,
            self.nar_size,
            &meta.references,
        )
    }

    pub fn preserve_added(&mut self, existing: &Self) {
        self.0.added.clone_from(&existing.added);
    }

    pub fn add_signature(&mut self, signature: NixSignature) -> Result<(), CoreError> {
        if self.manifest.is_some() {
            return Err(entry_error::AlreadyBound2
                .build()
                .context(core_error::InvalidEntry2));
        }
        self.0.narinfo_meta.0.signatures.push(signature);
        Ok(())
    }

    /// 只接收与当前归档和 Nix 指纹一致的清单，保留构建平台、来源和添加时间。
    pub fn adopt_manifest(&mut self, stored: Self) -> Result<(), CoreError> {
        if stored.manifest.is_none()
            || self.nar_digest != stored.nar_digest
            || self.narinfo_meta.file_size != stored.narinfo_meta.file_size
            || self.fingerprint() != stored.fingerprint()
        {
            return Err(entry_error::ManifestMismatch2
                .build()
                .context(core_error::InvalidEntry2));
        }
        self.0.manifest = stored.0.manifest;
        self.0.narinfo_meta = stored.0.narinfo_meta;
        Ok(())
    }

    /// 零开销获取 NAR 基础文件名
    pub fn nar_basename(&self) -> &str {
        &self.narinfo_meta.nar_basename
    }

    /// 按需渲染出标准 Nix .narinfo 文本
    pub fn to_narinfo_string(&self) -> String {
        self.narinfo_meta.render(self.nar_size)
    }

    /// 获取关联的 StoreHash
    pub fn store_hash(&self) -> &StoreHash {
        self.narinfo_meta.store_hash()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexEntryWire {
    #[serde(default, deserialize_with = "omitted_only")]
    manifest: Option<PathManifest>,
    name: String,
    #[serde(deserialize_with = "explicit_option")]
    system: Option<SystemArch>,
    narinfo_meta: NarInfoMeta,
    nar_digest: NarDigest,
    nar_size: NonZeroU64,
    added: Timestamp,
    #[serde(deserialize_with = "explicit_option")]
    origin: Option<OriginMetadata>,
}

impl<'de> Deserialize<'de> for IndexEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = IndexEntryWire::deserialize(deserializer)?;
        Self::try_from(IndexEntryFields {
            manifest: wire.manifest,
            name: wire.name,
            system: wire.system,
            narinfo_meta: wire.narinfo_meta,
            nar_digest: wire.nar_digest,
            nar_size: wire.nar_size,
            added: wire.added,
            origin: wire.origin,
        })
        .map_err(DeError::custom)
    }
}

// 空索引的公钥、空分片的 Blob 摘要在 v10 中使用空串。业务层只持有明确的缺省或已解析值。
fn empty_string<S: Serializer, T: AsRef<str>>(value: &Option<T>, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(value.as_ref().map(AsRef::as_ref).unwrap_or_default())
}
fn optional_text<'de, D: Deserializer<'de>, T: FromStr<Err = TypeError>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    let text = String::deserialize(d)?;
    if text.is_empty() {
        Ok(None)
    } else {
        text.parse().attach().map(Some).map_err(DeError::custom)
    }
}
readonly!(ShardDescriptor, ShardDescriptorFields);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShardDescriptorFields {
    pub shard_id: ShardId,
    pub blob: Option<ShardBlob>,
    pub merkle_hash: ShardMerkleHash,
}

#[must_use]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShardBlob {
    pub digest: ShardBlobDigest,
    pub compressed_size: NonZeroU64,
    pub uncompressed_size: NonZeroU64,
    pub entry_count: NonZeroUsize,
}

impl Serialize for ShardDescriptorFields {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let blob = self.blob.as_ref();
        ShardDescriptorWire {
            shard_id: self.shard_id,
            prefix: shard_id_to_prefix(self.shard_id),
            blob_digest: blob.map(|b| b.digest.clone()),
            compressed_size: blob.map_or(0, |b| b.compressed_size.get()),
            uncompressed_size: blob.map_or(0, |b| b.uncompressed_size.get()),
            entry_count: blob.map_or(0, |b| b.entry_count.get()),
            merkle_hash: self.merkle_hash.clone(),
        }
        .serialize(s)
    }
}

impl ShardDescriptor {
    pub fn empty(shard_id: ShardId) -> Result<Self, CoreError> {
        let merkle_hash = ShardDataPayload::new(shard_id)
            .attach()?
            .compute_merkle_hash()
            .attach()?;
        Ok(Self(ShardDescriptorFields {
            shard_id,
            blob: None,
            merkle_hash,
        }))
    }

    pub fn new(
        shard_id: ShardId,
        digest: ShardBlobDigest,
        compressed_size: u64,
        uncompressed_size: u64,
        entry_count: usize,
        merkle_hash: ShardMerkleHash,
    ) -> Result<Self, CoreError> {
        let invalid = || {
            index_error::Size2 { id: shard_id }
                .build()
                .context(core_error::InvalidIndex2)
        };
        let blob = ShardBlob {
            digest,
            compressed_size: NonZeroU64::new(compressed_size).ok_or_else(invalid)?,
            uncompressed_size: NonZeroU64::new(uncompressed_size).ok_or_else(invalid)?,
            entry_count: NonZeroUsize::new(entry_count).ok_or_else(invalid)?,
        };
        Ok(Self(ShardDescriptorFields {
            shard_id,
            blob: Some(blob),
            merkle_hash,
        }))
    }

    pub fn is_empty(&self) -> bool {
        self.blob.is_none()
    }

    pub fn entry_count(&self) -> usize {
        self.blob.as_ref().map_or(0, |b| b.entry_count.get())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardDescriptorWire {
    shard_id: ShardId,
    prefix: String,
    #[serde(serialize_with = "empty_string", deserialize_with = "optional_text")]
    blob_digest: Option<ShardBlobDigest>,
    compressed_size: u64,
    uncompressed_size: u64,
    entry_count: usize,
    merkle_hash: ShardMerkleHash,
}

impl<'de> Deserialize<'de> for ShardDescriptor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ShardDescriptorWire::deserialize(deserializer)?;
        let id = wire.shard_id;
        if wire.prefix != shard_id_to_prefix(id) {
            return Err(DeError::custom(index_error::Prefix2 { id }.build()));
        }
        if let Some(digest) = wire.blob_digest {
            return Self::new(
                id,
                digest,
                wire.compressed_size,
                wire.uncompressed_size,
                wire.entry_count,
                wire.merkle_hash,
            )
            .map_err(DeError::custom);
        }
        let empty = Self::empty(id).map_err(DeError::custom)?;
        if wire.entry_count != 0
            || wire.compressed_size != 0
            || wire.uncompressed_size != 0
            || wire.merkle_hash != empty.merkle_hash
        {
            return Err(DeError::custom(index_error::Empty2 { id }.build()));
        }
        Ok(empty)
    }
}

readonly!(CacheIndexRoot, CacheIndexRootFields);

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CacheIndexRootFields {
    version: Version<SCHEMA_VERSION_V10>,
    pub repo: Repository,
    pub registry: RegistryHost,
    pub generated: Timestamp,
    #[serde(serialize_with = "empty_string")]
    pub public_key: Option<PublicKey>,
    /// 32 个分片描述符列表
    pub shards: [ShardDescriptor; NUM_SHARDS],
    #[serde(skip)]
    total: usize,
    /// 全局 Merkle 根摘要
    pub merkle_root: String,
}

impl CacheIndexRoot {
    /// 创建一个全新的 Schema v10 全局分片索引根目录 (包含 32 个空分片描述符)
    pub fn new(repo: impl Into<String>, registry: impl Into<String>) -> Result<Self, CoreError> {
        Self::for_repository(
            Repository::try_from(repo.into()).context(core_error::Type2)?,
            &RegistryHost::try_from(registry.into()).context(core_error::Type2)?,
        )
        .attach()
    }

    pub fn for_repository(repo: Repository, registry: &RegistryHost) -> Result<Self, CoreError> {
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for id in ShardId::all() {
            shards.push(
                ShardDescriptor::empty(id).expect("the fixed v10 shard range must always be valid"),
            );
        }
        let shards: [ShardDescriptor; NUM_SHARDS] =
            shards.try_into().expect("每个分片编号恰有一个描述符");
        let merkle_root = compute_merkle_root(&shards)
            .expect("a freshly created complete shard set must have a valid Merkle root");

        let root = Self(CacheIndexRootFields {
            version: Version,
            repo,
            registry: registry.clone(),
            generated: Timestamp::seconds(UtcDateTime::now()).context(core_error::Type2)?,
            public_key: None,
            shards,
            total: 0,
            merkle_root,
        });
        Ok(root)
    }

    pub fn find_shard(&self, hash: &StoreHash) -> &ShardDescriptor {
        self.find_shard_by_id(calculate_shard_id(hash))
    }

    pub fn find_shard_by_id(&self, id: ShardId) -> &ShardDescriptor {
        &self.shards[usize::from(id)]
    }

    pub fn total_entries(&self) -> usize {
        self.total
    }

    /// 替换描述符时同步更新根摘要，失败时保留原索引。
    pub fn replace_shard(&mut self, descriptor: ShardDescriptor) -> Result<(), CoreError> {
        if self.public_key.is_none() && !descriptor.is_empty() {
            return Err(index_error::PublicKey2
                .build()
                .context(core_error::InvalidIndex2));
        }
        let mut shards = self.shards.clone();
        let index = usize::from(descriptor.shard_id);
        shards[index] = descriptor;
        let total = Self::count(&shards).attach()?;
        self.0.merkle_root = compute_merkle_root(&shards).attach()?;
        self.0.shards = shards;
        self.0.total = total;
        Ok(())
    }

    pub fn set_publication(&mut self, generated: Timestamp, key: PublicKey) {
        self.0.generated = generated;
        self.0.public_key = Some(key);
    }

    fn count(shards: &[ShardDescriptor]) -> Result<usize, CoreError> {
        shards
            .iter()
            .try_fold(0usize, |total, shard| {
                total.checked_add(shard.entry_count())
            })
            .ok_or(
                index_error::EntryOverflow2
                    .build()
                    .context(core_error::InvalidIndex2),
            )
    }

    /// 直接判断 StoreHash 所在的分片是否为空 (O(1) 确定性硬件级零误杀硬过滤)
    pub fn is_shard_empty(&self, hash: &StoreHash) -> bool {
        self.find_shard(hash).is_empty()
    }

    fn from_wire(wire: CacheIndexRootWire) -> Result<Self, CoreError> {
        let invalid = |details: IndexError| details.context(core_error::InvalidIndex2);
        let total = Self::count(&wire.shards).attach()?;
        if wire.public_key.is_none() && total > 0 {
            return Err(invalid(index_error::PublicKey2.build()));
        }
        for (index, shard) in wire.shards.iter().enumerate() {
            if usize::from(shard.shard_id) != index {
                return Err(invalid(
                    index_error::Order2 {
                        index,
                        id: shard.shard_id,
                    }
                    .build(),
                ));
            }
        }
        let expected = compute_merkle_root(&wire.shards).attach()?;
        if expected != wire.merkle_root {
            return Err(invalid(
                index_error::Merkle2 {
                    expected,
                    actual: wire.merkle_root.clone(),
                }
                .build(),
            ));
        }
        Ok(Self(CacheIndexRootFields {
            version: wire.version,
            repo: wire.repo,
            registry: wire.registry,
            generated: wire.generated,
            public_key: wire.public_key,
            shards: wire.shards,
            merkle_root: expected,
            total,
        }))
    }

    pub fn validate_for<L: IndexValidationLimits>(
        &self,
        repo: &Repository,
        registry: &RegistryHost,
        limits: &L,
    ) -> Result<(), CoreError> {
        if &self.repo != repo || &self.registry != registry {
            return Err(index_error::TargetMismatch2
                .build()
                .context(core_error::InvalidIndex2));
        }
        let mut errors = Vec::new();
        for shard in &self.shards {
            if let Some(blob) = &shard.blob {
                if blob.uncompressed_size.get() > limits.max_uncompressed_bytes() {
                    errors.push(
                        core_error::LimitExceeded2 {
                            target: LimitTarget::ShardBytes(shard.shard_id),
                            limit: limits.max_uncompressed_bytes(),
                            actual: blob.uncompressed_size.get(),
                        }
                        .build(),
                    );
                }
                if widen(blob.entry_count.get()) > limits.max_shard_entries() {
                    errors.push(
                        core_error::LimitExceeded2 {
                            target: LimitTarget::ShardEntries(shard.shard_id),
                            limit: limits.max_shard_entries(),
                            actual: widen(blob.entry_count.get()),
                        }
                        .build(),
                    );
                }
            }
        }
        checked(errors).attach()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheIndexRootWire {
    version: Version<SCHEMA_VERSION_V10>,
    repo: Repository,
    registry: RegistryHost,
    generated: Timestamp,
    #[serde(deserialize_with = "optional_text")]
    public_key: Option<PublicKey>,
    shards: [ShardDescriptor; NUM_SHARDS],
    merkle_root: String,
}

impl<'de> Deserialize<'de> for CacheIndexRoot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = CacheIndexRootWire::deserialize(deserializer)?;
        Self::from_wire(wire).map_err(DeError::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShardPrefix(ShardId);
impl Serialize for ShardPrefix {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&shard_id_to_prefix(self.0))
    }
}

readonly!(ShardDataPayload, ShardDataPayloadFields);

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShardDataPayloadFields {
    version: Version<SCHEMA_VERSION_V10>,
    pub shard_id: ShardId,
    prefix: ShardPrefix,
    pub entries: HashMap<StoreHash, IndexEntry>,
}

impl ShardDataPayload {
    pub fn new(shard_id: ShardId) -> Result<Self, CoreError> {
        Ok(Self(ShardDataPayloadFields {
            version: Version,
            shard_id,
            prefix: ShardPrefix(shard_id),
            entries: HashMap::new(),
        }))
    }

    pub fn with_entries(
        shard_id: ShardId,
        entries: HashMap<StoreHash, IndexEntry>,
    ) -> Result<Self, CoreError> {
        let invalid = |details: ShardError| details.context(core_error::InvalidShard2);
        let id = shard_id;
        let mut errors = Vec::new();
        for (hash, entry) in &entries {
            if hash.shard_id() != id {
                errors.push(invalid(
                    shard_error::WrongShard2 {
                        hash: hash.clone(),
                        id,
                    }
                    .build(),
                ));
            }
            if entry.store_hash() != hash {
                errors.push(invalid(
                    shard_error::Path2 {
                        hash: hash.clone(),
                        path: Box::new(entry.narinfo_meta.store_path.clone()),
                    }
                    .build(),
                ));
            }
        }
        checked(errors).attach()?;
        Ok(Self(ShardDataPayloadFields {
            version: Version,
            shard_id,
            prefix: ShardPrefix(shard_id),
            entries,
        }))
    }

    pub fn compute_merkle_hash(&self) -> Result<ShardMerkleHash, CoreError> {
        compute_shard_merkle_hash(self).attach()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn into_entries(self) -> HashMap<StoreHash, IndexEntry> {
        self.0.entries
    }

    pub fn validate_for<L: IndexValidationLimits>(
        &self,
        shard_id: ShardId,
        limits: &L,
    ) -> Result<(), CoreError> {
        if self.shard_id != shard_id {
            return Err(shard_error::Mismatch2 {
                expected: shard_id,
                actual: self.shard_id,
            }
            .build()
            .context(core_error::InvalidShard2));
        }
        let mut errors = Vec::new();
        if widen(self.entries.len()) > limits.max_shard_entries() {
            errors.push(
                core_error::LimitExceeded2 {
                    target: LimitTarget::ShardEntries(shard_id),
                    limit: limits.max_shard_entries(),
                    actual: widen(self.entries.len()),
                }
                .build(),
            );
        }
        for entry in self.entries.values() {
            if entry.nar_size.get() > limits.max_nar_size() {
                errors.push(
                    core_error::LimitExceeded2 {
                        target: LimitTarget::NarSize(Box::new(
                            entry.narinfo_meta.store_path.clone(),
                        )),
                        limit: limits.max_nar_size(),
                        actual: entry.nar_size.get(),
                    }
                    .build(),
                );
            }
        }
        checked(errors).attach()
    }

    pub fn validate_merkle_hash(&self, expected: &ShardMerkleHash) -> Result<(), CoreError> {
        let actual = self.compute_merkle_hash().attach()?;
        if &actual != expected {
            return Err(shard_error::Merkle2 {
                expected: expected.clone(),
                actual,
            }
            .build()
            .context(core_error::InvalidShard2));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardDataPayloadWire {
    #[serde(rename = "version")]
    _version: Version<SCHEMA_VERSION_V10>,
    shard_id: ShardId,
    prefix: String,
    #[serde(deserialize_with = "unique_hash")]
    entries: HashMap<StoreHash, IndexEntry>,
}

impl<'de> Deserialize<'de> for ShardDataPayload {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ShardDataPayloadWire::deserialize(deserializer)?;
        let id = wire.shard_id;
        if wire.prefix != shard_id_to_prefix(id) {
            return Err(DeError::custom(shard_error::Prefix2 { id }.build()));
        }
        Self::with_entries(id, wire.entries).map_err(DeError::custom)
    }
}

/// 每个捕获路径恰有一种处理结果。只有新上传的路径携带新索引条目。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(
    rename_all = "snake_case",
    tag = "kind",
    content = "entry",
    deny_unknown_fields
)]
pub enum PathOutcome {
    Uploaded(Box<IndexEntry>),
    Reused,
    Official,
}

readonly!(BuildReceipt, BuildReceiptFields);

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BuildReceiptFields {
    version: Version<RECEIPT_VERSION>,
    pub system: SystemArch,
    pub repo: Repository,
    pub origin: OriginMetadata,
    pub timestamp: Timestamp,
    pub public_key: Option<PublicKey>,
    pub outcomes: HashMap<StoreHash, PathOutcome>,
    pub active_gc_roots: Vec<StoreHash>,
}

impl BuildReceipt {
    pub fn new(
        system: SystemArch,
        repo: Repository,
        timestamp: Timestamp,
        public_key: Option<PublicKey>,
        outcomes: HashMap<StoreHash, PathOutcome>,
        active_gc_roots: Vec<StoreHash>,
        origin: OriginMetadata,
    ) -> Result<Self, CoreError> {
        let receipt = Self(BuildReceiptFields {
            version: Version,
            system,
            repo,
            origin,
            timestamp,
            public_key,
            outcomes,
            active_gc_roots,
        });
        receipt.into_checked().attach()
    }

    fn into_checked(self) -> Result<Self, CoreError> {
        let invalid = |details: ReceiptError| details.context(core_error::InvalidReceipt2);
        let mut errors = Vec::new();
        let mut roots = HashSet::new();
        for hash in &self.active_gc_roots {
            if !roots.insert(hash) || !self.outcomes.contains_key(hash) {
                errors.push(invalid(receipt_error::Root2 { hash: hash.clone() }.build()));
            }
        }
        for (hash, outcome) in &self.outcomes {
            let PathOutcome::Uploaded(entry) = outcome else {
                continue;
            };
            if entry.origin() != Some(&self.origin) {
                errors.push(
                    core_error::ReceiptOriginMismatch2 {
                        hash: hash.clone(),
                        expected: Box::new(self.origin.clone()),
                        actual: entry.origin().cloned().map(Box::new),
                    }
                    .build(),
                );
            }
            if entry.system() != Some(self.system) {
                errors.push(invalid(
                    receipt_error::System2 { hash: hash.clone() }.build(),
                ));
            }
            if entry.store_hash() != hash {
                errors.push(invalid(
                    receipt_error::Path2 {
                        hash: hash.clone(),
                        path: Box::new(entry.narinfo_meta.store_path.clone()),
                    }
                    .build(),
                ));
            }
        }
        checked(errors).attach()?;
        Ok(self)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildReceiptWire {
    version: Version<RECEIPT_VERSION>,
    system: SystemArch,
    repo: Repository,
    origin: OriginMetadata,
    timestamp: Timestamp,
    #[serde(deserialize_with = "explicit_option")]
    public_key: Option<PublicKey>,
    #[serde(deserialize_with = "unique_hash")]
    outcomes: HashMap<StoreHash, PathOutcome>,
    active_gc_roots: Vec<StoreHash>,
}

impl<'de> Deserialize<'de> for BuildReceipt {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = BuildReceiptWire::deserialize(deserializer)?;
        let receipt = Self(BuildReceiptFields {
            version: wire.version,
            system: wire.system,
            repo: wire.repo,
            origin: wire.origin,
            timestamp: wire.timestamp,
            public_key: wire.public_key,
            outcomes: wire.outcomes,
            active_gc_roots: wire.active_gc_roots,
        });
        receipt.into_checked().map_err(DeError::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_runtime_os;

    #[test]
    fn normalize_runtime_os_maps_macos_to_darwin() {
        assert_eq!(normalize_runtime_os("macos"), "darwin");
        assert_eq!(normalize_runtime_os("linux"), "linux");
    }
}
