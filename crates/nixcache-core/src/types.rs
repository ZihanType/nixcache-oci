use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet},
    env, fmt,
    ops::Deref,
    str::FromStr,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as DeError};
use strum::{EnumIter, IntoEnumIterator, VariantArray};
use time::UtcDateTime;

use crate::{
    EntryError, IndexError, OriginMetadata, ReceiptError, ShardError,
    error::{CoreError, LimitTarget, TypeError, checked},
    maps::unique_hash,
    sharding::{
        calculate_shard_id, compute_merkle_root, compute_shard_merkle_hash, shard_id_to_prefix,
    },
    signature::{fingerprint, nix32},
    timestamp,
};

// 只提供字段的不可变借用。构造、反序列化和受控修改均须通过相同的约束。
macro_rules! readonly {
    ($name:ident, $fields:ident) => {
        #[derive(Serialize, Clone, Debug, PartialEq, Eq)]
        #[serde(transparent)]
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
pub struct StoreHash(String);

impl StoreHash {
    pub fn parse(s: &str) -> Result<Self, TypeError> {
        if s.len() != 32 {
            return Err(TypeError::StoreHashInvalidLength { actual: s.len() });
        }
        for (index, c) in s.chars().enumerate() {
            if !matches!(c, '0'..='9' | 'a'..='d' | 'f'..='n' | 'p'..='s' | 'v'..='z') {
                return Err(TypeError::StoreHashInvalidChar { char: c, index });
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

    pub fn shard_id(&self) -> u16 {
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
        Self::parse(s)
    }
}

impl TryFrom<&str> for StoreHash {
    type Error = TypeError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::parse(s)
    }
}

impl TryFrom<String> for StoreHash {
    type Error = TypeError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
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
pub struct NarDigest(String);

impl NarDigest {
    pub fn parse(s: &str) -> Result<Self, TypeError> {
        let Some((algo, hex)) = s.split_once(':') else {
            return Err(TypeError::NarDigestMissingPrefix { raw: s.to_string() });
        };
        if algo != "sha256" {
            return Err(TypeError::NarDigestInvalidAlgorithm {
                algorithm: algo.to_string(),
            });
        }
        if hex.len() != 64 {
            return Err(TypeError::NarDigestInvalidHexLength { actual: hex.len() });
        }
        for (index, c) in hex.chars().enumerate() {
            if !c.is_ascii_hexdigit() {
                return Err(TypeError::NarDigestInvalidHexChar { char: c, index });
            }
        }
        Ok(Self(format!("sha256:{}", hex.to_ascii_lowercase())))
    }

    pub fn new_sha256(hex: &str) -> Result<Self, TypeError> {
        Self::parse(&format!("sha256:{}", hex))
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
        Self::parse(s)
    }
}

impl TryFrom<&str> for NarDigest {
    type Error = TypeError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::parse(s)
    }
}

impl TryFrom<String> for NarDigest {
    type Error = TypeError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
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
        let os = os.trim().to_ascii_lowercase();
        let arch = architecture.trim().to_ascii_lowercase();
        let variant = variant.map(|v| v.trim().to_ascii_lowercase());

        Ok(match (os.as_str(), arch.as_str(), variant.as_deref()) {
            ("linux", "amd64" | "x86_64", _) => Self::X86_64Linux,
            ("linux", "arm64" | "aarch64", _) => Self::Aarch64Linux,
            ("darwin", "amd64" | "x86_64", _) => Self::X86_64Darwin,
            ("darwin", "arm64" | "aarch64", _) => Self::Aarch64Darwin,
            ("linux", "386" | "i686" | "i386", _) => Self::I686Linux,
            ("linux", "arm", Some("v7") | Some("7")) | ("linux", "armv7l", _) => Self::Armv7lLinux,
            ("linux", "arm", Some("v6") | Some("6")) | ("linux", "armv6l", _) => Self::Armv6lLinux,
            ("linux", "riscv64", _) => Self::Riscv64Linux,
            ("freebsd", "arm64" | "aarch64", _) => Self::Aarch64Freebsd,
            ("freebsd", "amd64" | "x86_64", _) => Self::X86_64Freebsd,
            ("freebsd", "386" | "i686" | "i386", _) => Self::I686Freebsd,
            ("netbsd", "amd64" | "x86_64", _) => Self::X86_64Netbsd,
            ("openbsd", "amd64" | "x86_64", _) => Self::X86_64Openbsd,
            ("linux", "mips64le" | "mips64el", _) => Self::Mips64elLinux,
            ("linux", "ppc64le" | "powerpc64le", _) => Self::Powerpc64leLinux,
            ("linux", "s390x", _) => Self::S390xLinux,
            ("wasi" | "wasip1", "wasm" | "wasm32", _) => Self::Wasm32Wasi,
            _ => {
                return Err(TypeError::UnknownSystemArch {
                    raw: format!("{os}/{arch}/{variant:?}"),
                });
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
    }

    pub fn parse_strict(s: &str) -> Result<Self, TypeError> {
        Self::all()
            .find(|arch| arch.as_str() == s)
            .ok_or_else(|| TypeError::UnknownSystemArch { raw: s.to_owned() })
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
        Self::parse_strict(s)
    }
}

impl TryFrom<&str> for SystemArch {
    type Error = TypeError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::parse_strict(s)
    }
}

impl TryFrom<String> for SystemArch {
    type Error = TypeError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse_strict(&s)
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

pub fn validate_store_path(value: &str) -> Result<StoreHash, TypeError> {
    let Some(basename) = value.strip_prefix("/nix/store/") else {
        return Err(TypeError::InvalidStorePathFormat {
            raw: value.to_string(),
        });
    };
    if basename.is_empty() || basename.contains('/') || basename.contains('\\') {
        return Err(TypeError::InvalidStorePathFormat {
            raw: value.to_string(),
        });
    }
    validate_store_path_basename(basename)
}

pub(crate) fn validate_store_path_basename(value: &str) -> Result<StoreHash, TypeError> {
    let Some((hash, name)) = value.split_once('-') else {
        return Err(TypeError::InvalidStorePathFormat {
            raw: value.to_string(),
        });
    };
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(TypeError::InvalidStorePathFormat {
            raw: value.to_string(),
        });
    }
    StoreHash::parse(hash)
}

pub(crate) fn normalize_store_reference(value: &str) -> Result<String, TypeError> {
    let basename = if value.starts_with("/nix/store/") {
        validate_store_path(value)?;
        value
            .strip_prefix("/nix/store/")
            .expect("validated StorePath prefix")
    } else {
        if value.contains('/') || value.contains('\\') {
            return Err(TypeError::InvalidStorePathFormat {
                raw: value.to_string(),
            });
        }
        validate_store_path_basename(value)?;
        value
    };
    Ok(basename.to_string())
}

pub(crate) fn validate_nar_basename(value: &str) -> Result<(), TypeError> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains("..")
        || value.contains('/')
        || value.contains('\\')
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(TypeError::InvalidNarBasename {
            raw: value.to_string(),
        });
    }
    Ok(())
}

pub(crate) fn validate_nix_hash(value: &str) -> Result<(), TypeError> {
    let Some((algorithm, separator, encoded)) = value
        .split_once(':')
        .map(|(algorithm, encoded)| (algorithm, ':', encoded))
        .or_else(|| {
            value
                .split_once('-')
                .map(|(algorithm, encoded)| (algorithm, '-', encoded))
        })
    else {
        return Err(TypeError::NixHashInvalidAlgorithm {
            algorithm: String::new(),
        });
    };
    if algorithm != "sha256" {
        return Err(TypeError::NixHashInvalidAlgorithm {
            algorithm: algorithm.to_string(),
        });
    }
    if separator == '-' && nix32(value).is_some() {
        return Ok(());
    }
    if separator == ':' && encoded.len() == 52 {
        for (index, byte) in encoded.bytes().enumerate() {
            if (index == 0 && byte > b'1')
                || !matches!(
                    byte,
                    b'0'..=b'9'
                        | b'a'..=b'd'
                        | b'f'..=b'n'
                        | b'p'..=b's'
                        | b'v'..=b'z'
                )
            {
                return Err(TypeError::NixHashInvalidChar {
                    char: byte as char,
                    index,
                });
            }
        }
        return Ok(());
    }
    if separator == ':'
        && encoded.len() == 64
        && encoded
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(());
    }
    Err(TypeError::NixHashInvalidLength {
        expected: "52 Nix base32, 64 lowercase hexadecimal, or 44 base64 characters",
        actual: encoded.len(),
    })
}

readonly!(NarInfoMeta, NarInfoFields);

/// 构造输入，缺省可选字段不影响必填字段的校验。
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct NarInfoFields {
    pub store_path: String,
    pub nar_basename: String,
    pub compression: Option<String>,
    pub file_hash: Option<String>,
    pub file_size: Option<u64>,
    pub nar_hash: String,
    pub references: Vec<String>,
    pub deriver: Option<String>,
    pub signatures: Vec<String>,
    pub ca: Option<String>,
}

pub(crate) fn valid_text(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.contains(char::is_control)
}

pub(crate) fn valid_repository(repo: &str) -> bool {
    repo.contains('/')
        && repo.split('/').all(|component| {
            !matches!(component, "" | "." | "..")
                && component
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
}

impl NarInfoFields {
    pub(crate) fn checked(self) -> Result<NarInfoMeta, EntryError> {
        self.validate()?;
        Ok(NarInfoMeta(self))
    }

    fn validate(&self) -> Result<(), EntryError> {
        let field = |field| move |source| EntryError::Field { field, source };
        validate_store_path(&self.store_path).map_err(field("StorePath"))?;
        validate_nar_basename(&self.nar_basename).map_err(field("URL"))?;
        if let Some(hash) = &self.file_hash {
            validate_nix_hash(hash).map_err(field("FileHash"))?;
        }
        for (key, text) in [("Compression", &self.compression), ("CA", &self.ca)] {
            if text.as_deref().is_some_and(|value| !valid_text(value)) {
                return Err(EntryError::Text(key));
            }
        }
        if self.signatures.iter().any(|sig| !valid_text(sig)) {
            return Err(EntryError::Text("Sig"));
        }
        if self.file_size == Some(0) {
            return Err(EntryError::Size("FileSize"));
        }
        validate_nix_hash(&self.nar_hash).map_err(field("NarHash"))?;
        for reference in &self.references {
            normalize_store_reference(reference).map_err(field("References"))?;
        }
        if let Some(deriver) = &self.deriver {
            let normalized = normalize_store_reference(deriver).map_err(field("Deriver"))?;
            if !normalized.ends_with(".drv") {
                return Err(EntryError::Deriver(deriver.clone()));
            }
        }
        Ok(())
    }
}

impl TryFrom<NarInfoFields> for NarInfoMeta {
    type Error = CoreError;
    fn try_from(fields: NarInfoFields) -> Result<Self, Self::Error> {
        fields
            .checked()
            .map_err(|details| CoreError::InvalidEntry { details })
    }
}

impl NarInfoMeta {
    pub fn validate_structure(&self) -> Result<(), CoreError> {
        self.0
            .validate()
            .map_err(|details| CoreError::InvalidEntry { details })
    }

    /// 从 store_path 中提取 32 字符 Nix 散列值
    pub fn store_hash(&self) -> Option<StoreHash> {
        validate_store_path(&self.store_path).ok()
    }

    /// 提取引用中的有效 StoreHash；任何损坏引用都会传播为错误。
    pub fn reference_hashes(&self) -> Result<Vec<StoreHash>, TypeError> {
        self.references
            .iter()
            .map(|reference| {
                let normalized = normalize_store_reference(reference)?;
                let (hash, _) = normalized.split_once('-').ok_or_else(|| {
                    TypeError::InvalidStorePathFormat {
                        raw: reference.clone(),
                    }
                })?;
                StoreHash::parse(hash)
            })
            .collect()
    }

    pub fn try_reference_hashes(&self) -> Result<Vec<StoreHash>, TypeError> {
        self.reference_hashes()
    }

    /// 渲染为标准 Nix .narinfo 文本
    pub fn render(&self, nar_size: u64) -> String {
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
            lines.push(format!("References: {}", self.references.join(" ")));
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

        lines.join("\n") + "\n"
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NarInfoMetaWire {
    store_path: String,
    nar_basename: String,
    #[serde(deserialize_with = "explicit_option")]
    compression: Option<String>,
    #[serde(deserialize_with = "explicit_option")]
    file_hash: Option<String>,
    #[serde(deserialize_with = "explicit_option")]
    file_size: Option<u64>,
    nar_hash: String,
    references: Vec<String>,
    #[serde(deserialize_with = "explicit_option")]
    deriver: Option<String>,
    signatures: Vec<String>,
    #[serde(deserialize_with = "explicit_option")]
    ca: Option<String>,
}

impl<'de> Deserialize<'de> for NarInfoMeta {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = NarInfoMetaWire::deserialize(deserializer)?;
        Self::try_from(NarInfoFields {
            store_path: wire.store_path,
            nar_basename: wire.nar_basename,
            compression: wire.compression,
            file_hash: wire.file_hash,
            file_size: wire.file_size,
            nar_hash: wire.nar_hash,
            references: wire.references,
            deriver: wire.deriver,
            signatures: wire.signatures,
            ca: wire.ca,
        })
        .map_err(DeError::custom)
    }
}

// 调用显式反序列化函数让 Serde 区分缺字段和显式 null。
fn explicit_option<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

fn omitted_only<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

readonly!(PathManifest, ManifestFields);

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ManifestFields {
    pub digest: NarDigest,
    pub binding: String,
}

impl PathManifest {
    pub fn try_new(digest: NarDigest, binding: String) -> Result<Self, CoreError> {
        if !valid_text(&binding) {
            return Err(CoreError::InvalidEntry {
                details: EntryError::Text("binding"),
            });
        }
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

readonly!(IndexEntry, IndexEntryFields);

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
    pub nar_size: u64,
    pub added: String,
    pub origin: Option<OriginMetadata>,
}

impl TryFrom<IndexEntryFields> for IndexEntry {
    type Error = CoreError;
    fn try_from(fields: IndexEntryFields) -> Result<Self, Self::Error> {
        let entry = Self(fields);
        entry.validate_structure()?;
        Ok(entry)
    }
}

impl IndexEntry {
    /// 只计算原始内容指纹。用于比较已验签的索引条目，不能据此推断签名有效。
    pub fn fingerprint(&self) -> Option<String> {
        let meta = &self.narinfo_meta;
        fingerprint(
            &meta.store_path,
            &meta.nar_hash,
            self.nar_size,
            &meta.references,
        )
    }

    pub fn validate_structure(&self) -> Result<(), CoreError> {
        let invalid = |details| CoreError::InvalidEntry { details };
        let path = &self.narinfo_meta.store_path;
        if path
            .split_once('-')
            .is_none_or(|(_, name)| self.name != name)
        {
            return Err(invalid(EntryError::Name {
                name: self.name.clone(),
                path: path.clone(),
            }));
        }
        if self.system.is_none() && (self.origin.is_some() || self.manifest.is_none()) {
            return Err(invalid(EntryError::MissingSystem));
        }
        if self.nar_size == 0 {
            return Err(invalid(EntryError::Size("NarSize")));
        }
        if timestamp::parse(&self.added).is_none() {
            return Err(invalid(EntryError::Added(self.added.clone())));
        }
        Ok(())
    }

    pub fn preserve_added(&mut self, existing: &Self) {
        self.0.added.clone_from(&existing.added);
    }

    pub fn add_signature(&mut self, signature: String) -> Result<(), CoreError> {
        if self.manifest.is_some() {
            return Err(CoreError::InvalidEntry {
                details: EntryError::AlreadyBound,
            });
        }
        if !valid_text(&signature) {
            return Err(CoreError::InvalidEntry {
                details: EntryError::Text("Sig"),
            });
        }
        self.0.narinfo_meta.0.signatures.push(signature);
        Ok(())
    }

    /// 只接收与当前归档和 Nix 指纹一致的清单，保留构建平台、来源和添加时间。
    pub fn adopt_manifest(&mut self, stored: Self) -> Result<(), CoreError> {
        if stored.manifest.is_none()
            || self.nar_digest != stored.nar_digest
            || self.narinfo_meta.file_size != stored.narinfo_meta.file_size
            || self
                .fingerprint()
                .is_none_or(|fingerprint| stored.fingerprint() != Some(fingerprint))
        {
            return Err(CoreError::InvalidEntry {
                details: EntryError::ManifestMismatch,
            });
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
    pub fn store_hash(&self) -> Option<StoreHash> {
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
    nar_size: u64,
    added: String,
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

readonly!(ShardDescriptor, ShardDescriptorFields);

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShardDescriptorFields {
    /// 分片前缀编号 (0..31)
    pub shard_id: u16,
    /// 对应的单字符 Nix Base32 前缀 (如 "0", "s")
    pub prefix: String,
    /// 该分片的数据 Blob OCI 内容寻址散列
    pub blob_digest: String,
    /// 压缩后大小 (Bytes)
    pub compressed_size: u64,
    /// 解压后大小 (Bytes)
    pub uncompressed_size: u64,
    /// 该分片包含的条目总数
    pub entry_count: usize,
    /// 该分片条目的 Merkle 散列校验值
    pub merkle_hash: String,
}

impl ShardDescriptor {
    pub fn validate_structure(&self) -> Result<(), CoreError> {
        let invalid = |details| CoreError::InvalidIndex { details };
        let id = self.shard_id;
        if id >= NUM_SHARDS as u16 {
            return Err(invalid(IndexError::ShardId(id)));
        }
        if self.prefix != shard_id_to_prefix(id) {
            return Err(invalid(IndexError::Prefix(id)));
        }
        if self.is_empty() {
            let expected = compute_shard_merkle_hash(id, &HashMap::new())?;
            if !self.blob_digest.is_empty()
                || self.compressed_size != 0
                || self.uncompressed_size != 0
                || self.merkle_hash != expected
            {
                return Err(invalid(IndexError::Empty(id)));
            }
        } else {
            for (field, value) in [
                ("blob_digest", &self.blob_digest),
                ("merkle_hash", &self.merkle_hash),
            ] {
                if !is_sha256(value) {
                    return Err(invalid(IndexError::Digest {
                        id,
                        field,
                        actual: value.clone(),
                    }));
                }
            }
            if self.compressed_size == 0 || self.uncompressed_size == 0 {
                return Err(invalid(IndexError::Size(id)));
            }
        }
        Ok(())
    }

    /// 创建一个空的初始分片描述符
    pub fn empty(shard_id: u16) -> Result<Self, CoreError> {
        let merkle_hash = compute_shard_merkle_hash(shard_id, &HashMap::new())?;
        Ok(Self(ShardDescriptorFields {
            shard_id,
            prefix: shard_id_to_prefix(shard_id),
            blob_digest: String::new(),
            compressed_size: 0,
            uncompressed_size: 0,
            entry_count: 0,
            merkle_hash,
        }))
    }

    pub fn new(
        shard_id: u16,
        blob_digest: impl Into<String>,
        compressed_size: u64,
        uncompressed_size: u64,
        entry_count: usize,
        merkle_hash: impl Into<String>,
    ) -> Result<Self, CoreError> {
        let value = Self(ShardDescriptorFields {
            shard_id,
            prefix: shard_id_to_prefix(shard_id),
            blob_digest: blob_digest.into(),
            compressed_size,
            uncompressed_size,
            entry_count,
            merkle_hash: merkle_hash.into(),
        });
        value.validate_structure()?;
        Ok(value)
    }

    pub fn is_empty(&self) -> bool {
        self.entry_count == 0
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardDescriptorWire {
    shard_id: u16,
    prefix: String,
    blob_digest: String,
    compressed_size: u64,
    uncompressed_size: u64,
    entry_count: usize,
    merkle_hash: String,
}

impl<'de> Deserialize<'de> for ShardDescriptor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ShardDescriptorWire::deserialize(deserializer)?;
        let value = Self(ShardDescriptorFields {
            shard_id: wire.shard_id,
            prefix: wire.prefix,
            blob_digest: wire.blob_digest,
            compressed_size: wire.compressed_size,
            uncompressed_size: wire.uncompressed_size,
            entry_count: wire.entry_count,
            merkle_hash: wire.merkle_hash,
        });
        value.validate_structure().map_err(DeError::custom)?;
        Ok(value)
    }
}

readonly!(CacheIndexRoot, CacheIndexRootFields);

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CacheIndexRootFields {
    pub version: u32,
    pub repo: String,
    pub registry: String,
    pub generated: String,
    pub public_key: String,
    /// 32 个分片描述符列表
    pub shards: Vec<ShardDescriptor>,
    /// 全局 Merkle 根摘要
    pub merkle_root: String,
}

impl CacheIndexRoot {
    /// 创建一个全新的 Schema v10 全局分片索引根目录 (包含 32 个空分片描述符)
    pub fn new(repo: impl Into<String>, registry: impl Into<String>) -> Result<Self, CoreError> {
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for id in 0..NUM_SHARDS {
            shards.push(
                ShardDescriptor::empty(id as u16)
                    .expect("the fixed v10 shard range must always be valid"),
            );
        }
        let merkle_root = compute_merkle_root(&shards)
            .expect("a freshly created complete shard set must have a valid Merkle root");

        let root = Self(CacheIndexRootFields {
            version: SCHEMA_VERSION_V10,
            repo: repo.into(),
            registry: registry.into(),
            generated: timestamp::seconds_z(UtcDateTime::now()),
            public_key: String::new(),
            shards,
            merkle_root,
        });
        root.validate_structure()?;
        Ok(root)
    }

    /// 根据 StoreHash 快速定位其所属分片的描述符
    pub fn find_shard(&self, hash: &StoreHash) -> Option<&ShardDescriptor> {
        let shard_id = calculate_shard_id(hash);
        self.shards.get(shard_id as usize)
    }

    /// 根据分片 ID (0..31) 获取描述符
    pub fn find_shard_by_id(&self, shard_id: u16) -> Option<&ShardDescriptor> {
        self.shards.get(shard_id as usize)
    }

    pub fn total_entries(&self) -> usize {
        self.shards.iter().map(|s| s.entry_count).sum()
    }

    /// 替换描述符时同步更新根摘要，失败时保留原索引。
    pub fn replace_shard(&mut self, descriptor: ShardDescriptor) -> Result<(), CoreError> {
        let mut shards = self.shards.clone();
        let index = usize::from(descriptor.shard_id);
        shards[index] = descriptor;
        Self::check_count(&shards)?;
        self.0.merkle_root = compute_merkle_root(&shards)?;
        self.0.shards = shards;
        Ok(())
    }

    pub fn set_publication(&mut self, generated: String, key: String) -> Result<(), CoreError> {
        if timestamp::parse(&generated).is_none() {
            return Err(CoreError::InvalidIndex {
                details: IndexError::Generated(generated),
            });
        }
        if !valid_text(&key) {
            return Err(CoreError::InvalidIndex {
                details: IndexError::PublicKey,
            });
        }
        self.0.generated = generated;
        self.0.public_key = key;
        Ok(())
    }

    fn check_count(shards: &[ShardDescriptor]) -> Result<(), CoreError> {
        shards
            .iter()
            .try_fold(0usize, |total, shard| total.checked_add(shard.entry_count))
            .ok_or(CoreError::InvalidIndex {
                details: IndexError::EntryOverflow,
            })?;
        Ok(())
    }

    /// 直接判断 StoreHash 所在的分片是否为空 (O(1) 确定性硬件级零误杀硬过滤)
    pub fn is_shard_empty(&self, hash: &StoreHash) -> bool {
        match self.find_shard(hash) {
            Some(shard) => shard.is_empty(),
            None => true,
        }
    }

    pub fn validate_structure(&self) -> Result<(), CoreError> {
        let invalid = |details| CoreError::InvalidIndex { details };
        if self.version != SCHEMA_VERSION_V10 {
            return Err(invalid(IndexError::Version {
                expected: SCHEMA_VERSION_V10,
                actual: self.version,
            }));
        }
        if !valid_repository(&self.repo) || !valid_text(&self.registry) {
            return Err(invalid(IndexError::Target));
        }
        if timestamp::parse(&self.generated).is_none() {
            return Err(invalid(IndexError::Generated(self.generated.clone())));
        }
        if !self.public_key.is_empty() && !valid_text(&self.public_key) {
            return Err(invalid(IndexError::PublicKey));
        }
        if self.shards.len() != NUM_SHARDS {
            return Err(invalid(IndexError::Count {
                expected: NUM_SHARDS,
                actual: self.shards.len(),
            }));
        }
        Self::check_count(&self.shards)?;
        for (index, shard) in self.shards.iter().enumerate() {
            if usize::from(shard.shard_id) != index {
                return Err(invalid(IndexError::Order {
                    index,
                    id: shard.shard_id,
                }));
            }
        }
        let expected = compute_merkle_root(&self.shards)?;
        if expected != self.merkle_root {
            return Err(invalid(IndexError::Merkle {
                expected,
                actual: self.merkle_root.clone(),
            }));
        }
        Ok(())
    }

    pub fn validate_for<L: IndexValidationLimits>(
        &self,
        repo: &str,
        registry: &str,
        limits: &L,
    ) -> Result<(), CoreError> {
        self.validate_structure()?;
        if self.repo != repo || self.registry != registry {
            return Err(CoreError::InvalidIndex {
                details: IndexError::TargetMismatch,
            });
        }
        let mut errors = Vec::new();
        for shard in &self.shards {
            if !shard.is_empty() {
                if shard.uncompressed_size > limits.max_uncompressed_bytes() {
                    errors.push(CoreError::LimitExceeded {
                        target: LimitTarget::ShardBytes(shard.shard_id),
                        limit: limits.max_uncompressed_bytes(),
                        actual: shard.uncompressed_size,
                    });
                }
                if shard.entry_count as u64 > limits.max_shard_entries() {
                    errors.push(CoreError::LimitExceeded {
                        target: LimitTarget::ShardEntries(shard.shard_id),
                        limit: limits.max_shard_entries(),
                        actual: shard.entry_count as u64,
                    });
                }
            }
        }
        checked(errors)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheIndexRootWire {
    version: u32,
    repo: String,
    registry: String,
    generated: String,
    public_key: String,
    shards: Vec<ShardDescriptor>,
    merkle_root: String,
}

impl<'de> Deserialize<'de> for CacheIndexRoot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = CacheIndexRootWire::deserialize(deserializer)?;
        let value = Self(CacheIndexRootFields {
            version: wire.version,
            repo: wire.repo,
            registry: wire.registry,
            generated: wire.generated,
            public_key: wire.public_key,
            shards: wire.shards,
            merkle_root: wire.merkle_root,
        });
        value.validate_structure().map_err(DeError::custom)?;
        Ok(value)
    }
}

readonly!(ShardDataPayload, ShardDataPayloadFields);

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShardDataPayloadFields {
    pub version: u32,
    pub shard_id: u16,
    pub prefix: String,
    pub entries: HashMap<StoreHash, IndexEntry>,
}

impl ShardDataPayload {
    pub fn new(shard_id: u16) -> Result<Self, CoreError> {
        if shard_id >= NUM_SHARDS as u16 {
            return Err(CoreError::InvalidShard {
                details: ShardError::Id(shard_id),
            });
        }
        Ok(Self(ShardDataPayloadFields {
            version: SCHEMA_VERSION_V10,
            shard_id,
            prefix: shard_id_to_prefix(shard_id),
            entries: HashMap::new(),
        }))
    }

    pub fn with_entries(
        shard_id: u16,
        entries: HashMap<StoreHash, IndexEntry>,
    ) -> Result<Self, CoreError> {
        let mut payload = Self::new(shard_id)?;
        payload.0.entries = entries;
        payload.validate_structure()?;
        Ok(payload)
    }

    pub fn compute_merkle_hash(&self) -> Result<String, CoreError> {
        compute_shard_merkle_hash(self.shard_id, &self.entries)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn validate_structure(&self) -> Result<(), CoreError> {
        let invalid = |details| CoreError::InvalidShard { details };
        if self.version != SCHEMA_VERSION_V10 {
            return Err(invalid(ShardError::Version {
                expected: SCHEMA_VERSION_V10,
                actual: self.version,
            }));
        }
        let id = self.shard_id;
        if id >= NUM_SHARDS as u16 {
            return Err(invalid(ShardError::Id(id)));
        }
        if self.prefix != shard_id_to_prefix(id) {
            return Err(invalid(ShardError::Prefix(id)));
        }
        let mut errors = Vec::new();
        for (hash, entry) in &self.entries {
            if hash.shard_id() != id {
                errors.push(invalid(ShardError::WrongShard {
                    hash: hash.clone(),
                    id,
                }));
            }
            if entry.store_hash().as_ref() != Some(hash) {
                errors.push(invalid(ShardError::Path {
                    hash: hash.clone(),
                    path: entry.narinfo_meta.store_path.clone(),
                }));
            }
        }
        checked(errors)
    }

    pub fn into_entries(self) -> HashMap<StoreHash, IndexEntry> {
        self.0.entries
    }

    pub fn validate_for<L: IndexValidationLimits>(
        &self,
        shard_id: u16,
        limits: &L,
    ) -> Result<(), CoreError> {
        self.validate_structure()?;
        if self.shard_id != shard_id {
            return Err(CoreError::InvalidShard {
                details: ShardError::Mismatch {
                    expected: shard_id,
                    actual: self.shard_id,
                },
            });
        }
        let mut errors = Vec::new();
        if self.entries.len() as u64 > limits.max_shard_entries() {
            errors.push(CoreError::LimitExceeded {
                target: LimitTarget::ShardEntries(shard_id),
                limit: limits.max_shard_entries(),
                actual: self.entries.len() as u64,
            });
        }
        for entry in self.entries.values() {
            if entry.nar_size > limits.max_nar_size() {
                errors.push(CoreError::LimitExceeded {
                    target: LimitTarget::NarSize(entry.narinfo_meta.store_path.clone()),
                    limit: limits.max_nar_size(),
                    actual: entry.nar_size,
                });
            }
        }
        checked(errors)
    }

    pub fn validate_merkle_hash(&self, expected: &str) -> Result<(), CoreError> {
        let actual = self.compute_merkle_hash()?;
        if actual != expected {
            return Err(CoreError::InvalidShard {
                details: ShardError::Merkle {
                    expected: expected.to_string(),
                    actual,
                },
            });
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShardDataPayloadWire {
    version: u32,
    shard_id: u16,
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
        let value = Self(ShardDataPayloadFields {
            version: wire.version,
            shard_id: wire.shard_id,
            prefix: wire.prefix,
            entries: wire.entries,
        });
        value.validate_structure().map_err(DeError::custom)?;
        Ok(value)
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 71
        && value.starts_with("sha256:")
        && value[7..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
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
    pub version: u32,
    pub system: SystemArch,
    pub repo: String,
    pub origin: OriginMetadata,
    pub timestamp: String,
    pub public_key: Option<String>,
    pub outcomes: HashMap<StoreHash, PathOutcome>,
    pub active_gc_roots: Vec<StoreHash>,
}

impl BuildReceipt {
    pub fn new(
        system: SystemArch,
        repo: String,
        timestamp: String,
        public_key: Option<String>,
        outcomes: HashMap<StoreHash, PathOutcome>,
        active_gc_roots: Vec<StoreHash>,
        origin: OriginMetadata,
    ) -> Result<Self, CoreError> {
        let receipt = Self(BuildReceiptFields {
            version: RECEIPT_VERSION,
            system,
            repo,
            origin,
            timestamp,
            public_key,
            outcomes,
            active_gc_roots,
        });
        receipt.validate_structure()?;
        Ok(receipt)
    }

    pub fn validate_structure(&self) -> Result<(), CoreError> {
        let invalid = |details| CoreError::InvalidReceipt { details };
        if self.version != RECEIPT_VERSION {
            return Err(invalid(ReceiptError::Version {
                expected: RECEIPT_VERSION,
                actual: self.version,
            }));
        }
        let mut errors = Vec::new();
        if !valid_repository(&self.repo) {
            errors.push(invalid(ReceiptError::Repository));
        }
        if timestamp::parse(&self.timestamp).is_none() {
            errors.push(invalid(ReceiptError::Timestamp(self.timestamp.clone())));
        }
        if self
            .public_key
            .as_deref()
            .is_some_and(|key| !valid_text(key))
        {
            errors.push(invalid(ReceiptError::PublicKey));
        }
        let mut roots = HashSet::new();
        for hash in &self.active_gc_roots {
            if !roots.insert(hash) || !self.outcomes.contains_key(hash) {
                errors.push(invalid(ReceiptError::Root(hash.clone())));
            }
        }
        for (hash, outcome) in &self.outcomes {
            let PathOutcome::Uploaded(entry) = outcome else {
                continue;
            };
            if entry.origin.as_ref() != Some(&self.origin) {
                errors.push(CoreError::ReceiptOriginMismatch {
                    hash: hash.clone(),
                    expected: Box::new(self.origin.clone()),
                    actual: entry.origin.clone().map(Box::new),
                });
            }
            if entry.system != Some(self.system) {
                errors.push(invalid(ReceiptError::System(hash.clone())));
            }
            if entry.store_hash().as_ref() != Some(hash) {
                errors.push(invalid(ReceiptError::Path {
                    hash: hash.clone(),
                    path: entry.narinfo_meta.store_path.clone(),
                }));
            }
        }
        checked(errors)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildReceiptWire {
    version: u32,
    system: SystemArch,
    repo: String,
    origin: OriginMetadata,
    timestamp: String,
    #[serde(deserialize_with = "explicit_option")]
    public_key: Option<String>,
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
        receipt.validate_structure().map_err(DeError::custom)?;
        Ok(receipt)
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
