//! 外部文本只在这里转成业务值。序列化保留原本参与 Nix 签名、时间关联或分片摘要的字节。
#[cfg(feature = "test-ghcr")]
use std::num::NonZeroU16;
use std::{
    borrow::Borrow,
    ffi::OsStr,
    fmt,
    hash::{Hash, Hasher},
    ops::Deref,
    path::Path,
    str::FromStr,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use error2::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use sha2::{Digest, Sha256};
use time::UtcDateTime;

use crate::{
    NarDigest, StoreHash, TypeError, error::type_error, signature::parse_nix32, timestamp,
};

macro_rules! text_value {
    ($name:ident) => {
        impl $name {
            pub fn as_str(&self) -> &str {
                &self.text
            }

            pub fn parse(value: &str) -> Result<Self, TypeError> {
                Self::try_from(value.to_owned()).attach()
            }
        }
        impl TryFrom<&str> for $name {
            type Error = TypeError;

            fn try_from(value: &str) -> Result<Self, TypeError> {
                Self::parse(value).attach()
            }
        }
        impl FromStr for $name {
            type Err = TypeError;

            fn from_str(value: &str) -> Result<Self, TypeError> {
                Self::parse(value).attach()
            }
        }
        impl Deref for $name {
            type Target = str;

            fn deref(&self) -> &str {
                self.as_str()
            }
        }
        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
                Self::try_from(String::deserialize(decoder)?).map_err(Error::custom)
            }
        }
        impl PartialEq<&str> for $name {
            fn eq(&self, rhs: &&str) -> bool {
                self.as_str() == *rhs
            }
        }
        impl PartialEq<String> for $name {
            fn eq(&self, rhs: &String) -> bool {
                self.as_str() == rhs
            }
        }
    };
}

/// 持久化身份只含规范主机和端口，测试服务只在专用功能中启用。
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[must_use]
pub struct RegistryHost {
    text: String,
}
text_value!(RegistryHost);
impl TryFrom<String> for RegistryHost {
    type Error = TypeError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text == "ghcr.io" {
            return Ok(Self { text });
        }
        #[cfg(feature = "test-ghcr")]
        if let Some(port) = text.strip_prefix("127.0.0.1:")
            && let Ok(number) = port.parse::<NonZeroU16>()
            && port == number.to_string()
        {
            return Ok(Self { text });
        }
        type_error::InvalidRegistry2.fail()
    }
}

const STORE: &str = "/nix/store/";

#[must_use]
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct StoreBasename {
    text: String,
    hash: StoreHash,
}

text_value!(StoreBasename);

impl TryFrom<String> for StoreBasename {
    type Error = TypeError;

    fn try_from(text: String) -> Result<Self, TypeError> {
        let Some((hash, name)) = text.split_once('-') else {
            return type_error::InvalidStorePathFormat2 { raw: text }.fail();
        };
        // Nix StorePath 名称上限 211 字节。指纹中的分号和逗号均不在允许的字符集中。
        if name.is_empty()
            || name.len() > 211
            || matches!(name, "." | "..")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
        {
            return type_error::InvalidStorePathFormat2 { raw: text }.fail();
        }
        let hash = StoreHash::parse(hash).attach()?;
        Ok(Self { text, hash })
    }
}

impl StoreBasename {
    pub fn from_reference(text: &str) -> Result<Self, TypeError> {
        Self::parse(text.strip_prefix(STORE).unwrap_or(text)).attach()
    }

    pub fn hash(&self) -> &StoreHash {
        &self.hash
    }

    pub fn name(&self) -> &str {
        self.text.split_once('-').expect("已解析的路径基名").1
    }

    pub fn to_path(&self) -> StorePath {
        StorePath {
            text: format!("{STORE}{self}"),
            basename: self.clone(),
        }
    }
}

#[must_use]
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct StorePath {
    text: String,
    basename: StoreBasename,
}

text_value!(StorePath);

impl TryFrom<String> for StorePath {
    type Error = TypeError;

    fn try_from(text: String) -> Result<Self, TypeError> {
        let Some(value) = text.strip_prefix(STORE) else {
            return type_error::InvalidStorePathFormat2 { raw: text }.fail();
        };
        let basename = StoreBasename::parse(value).attach()?;
        Ok(Self { text, basename })
    }
}

impl StorePath {
    pub fn hash(&self) -> &StoreHash {
        self.basename.hash()
    }

    pub fn basename(&self) -> &StoreBasename {
        &self.basename
    }

    pub fn name(&self) -> &str {
        self.basename.name()
    }
}

// 仅在需要派生的角色收紧文件名，普通 Store 路径仍允许非派生产物。
#[must_use]
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct DerivationName {
    text: String,
}
text_value!(DerivationName);
impl TryFrom<String> for DerivationName {
    type Error = TypeError;

    fn try_from(value: String) -> Result<Self, TypeError> {
        Self::try_from(StoreBasename::try_from(value).attach()?).attach()
    }
}
impl TryFrom<StoreBasename> for DerivationName {
    type Error = TypeError;

    fn try_from(name: StoreBasename) -> Result<Self, TypeError> {
        if !name.ends_with(".drv") {
            return type_error::InvalidDeriver2 { value: name.text }.fail();
        }
        Ok(Self { text: name.text })
    }
}
impl DerivationName {
    pub fn from_reference(value: &str) -> Result<Self, TypeError> {
        Self::try_from(StoreBasename::from_reference(value).attach()?).attach()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "StorePath")]
#[must_use]
pub struct DerivationPath(StorePath);

impl TryFrom<StorePath> for DerivationPath {
    type Error = TypeError;

    fn try_from(path: StorePath) -> Result<Self, TypeError> {
        if !path.ends_with(".drv") {
            return type_error::InvalidDeriver2 { value: path.text }.fail();
        }
        Ok(Self(path))
    }
}
impl FromStr for DerivationPath {
    type Err = TypeError;

    fn from_str(value: &str) -> Result<Self, TypeError> {
        Self::try_from(StorePath::parse(value).attach()?).attach()
    }
}
impl DerivationPath {
    pub fn basename(&self) -> DerivationName {
        DerivationName {
            text: self.0.basename.text.clone(),
        }
    }

    pub fn name(&self) -> &str {
        self.0.name()
    }
}
impl Deref for DerivationPath {
    type Target = str;

    fn deref(&self) -> &str {
        self.0.as_str()
    }
}
impl AsRef<OsStr> for DerivationPath {
    fn as_ref(&self) -> &OsStr {
        self.0.as_ref()
    }
}
impl fmt::Display for DerivationPath {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl AsRef<StoreBasename> for StorePath {
    fn as_ref(&self) -> &StoreBasename {
        self.basename()
    }
}

impl AsRef<StoreBasename> for StoreBasename {
    fn as_ref(&self) -> &StoreBasename {
        self
    }
}

impl Borrow<str> for StorePath {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl Hash for StorePath {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

impl AsRef<OsStr> for StorePath {
    fn as_ref(&self) -> &OsStr {
        OsStr::new(self.as_str())
    }
}

impl AsRef<Path> for StorePath {
    fn as_ref(&self) -> &Path {
        Path::new(self.as_str())
    }
}

#[must_use]
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct NixHash {
    text: String,
    nix32: String,
}

text_value!(NixHash);

impl TryFrom<String> for NixHash {
    type Error = TypeError;

    fn try_from(text: String) -> Result<Self, TypeError> {
        let nix32 = parse_nix32(&text).attach()?;
        Ok(Self { text, nix32 })
    }
}

impl NixHash {
    /// 同一份 SHA-256 的 SRI、十六进制和 Nix32 表示在压缩键中必须相等。
    pub fn canonical(&self) -> Self {
        Self {
            text: format!("sha256:{}", self.nix32),
            nix32: self.nix32.clone(),
        }
    }

    pub fn nix32(&self) -> &str {
        &self.nix32
    }
}

macro_rules! signed_text {
    ($name:ident, $length:literal, $error:ident) => {
        #[must_use]
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct $name {
            text: String,
            decoded: [u8; $length],
        }
        text_value!($name);
        impl $name {
            pub fn name(&self) -> &str {
                self.text.split_once(':').expect("已解析的 Nix 密钥名").0
            }

            pub fn decoded(&self) -> &[u8; $length] {
                &self.decoded
            }
        }
        impl TryFrom<String> for $name {
            type Error = TypeError;

            fn try_from(text: String) -> Result<Self, TypeError> {
                let (name, payload) = text.split_once(':').context(type_error::$error)?;
                if name.is_empty()
                    || name.contains(char::is_control)
                    || name.contains(char::is_whitespace)
                {
                    return type_error::$error.fail();
                }
                let decoded = STANDARD
                    .decode(payload)
                    .map_err(|_| type_error::$error.build())?
                    .try_into()
                    .map_err(|_| type_error::$error.build())?;
                Ok(Self { text, decoded })
            }
        }
    };
}

// Nix 采用 Ed25519，公钥长度 32 字节，签名长度 64 字节。结构正确不代替信任根核对和验签。
signed_text!(PublicKey, 32, InvalidPublicKey2);
signed_text!(NixSignature, 64, InvalidSignature2);

impl PublicKey {
    /// 只绑定签名者名称。调用方仍须核对原文和签名。
    pub fn signature(&self, decoded: [u8; 64]) -> NixSignature {
        NixSignature {
            text: format!("{}:{}", self.name(), STANDARD.encode(decoded)),
            decoded,
        }
    }
}

#[must_use]
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Repository {
    text: String,
}

text_value!(Repository);

impl TryFrom<String> for Repository {
    type Error = TypeError;

    fn try_from(text: String) -> Result<Self, TypeError> {
        if let Some((owner, name)) = text.split_once('/')
            && !owner.is_empty()
            && !matches!(name, "" | "." | "..")
            && owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            Ok(Self {
                text: text.to_ascii_lowercase(),
            })
        } else {
            type_error::InvalidRepository2.fail()
        }
    }
}

#[must_use]
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Timestamp {
    utc: UtcDateTime,
    text: String,
}

text_value!(Timestamp);

impl TryFrom<String> for Timestamp {
    type Error = TypeError;

    fn try_from(text: String) -> Result<Self, TypeError> {
        match timestamp::parse(&text) {
            Some(utc) => Ok(Self { utc, text }),
            None => type_error::InvalidTimestamp2 { value: text }.fail(),
        }
    }
}

impl Timestamp {
    pub fn utc(&self) -> UtcDateTime {
        self.utc
    }

    pub fn precise(at: UtcDateTime) -> Result<Self, TypeError> {
        Self::try_from(timestamp::precise_offset(at)).attach()
    }

    pub fn seconds(at: UtcDateTime) -> Result<Self, TypeError> {
        Self::try_from(timestamp::seconds_z(at)).attach()
    }
}

macro_rules! hex_id {
    ($name:ident, $error:ident) => {
        #[must_use]
        #[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
        pub struct $name {
            text: String,
        }
        text_value!($name);
        impl $name {
            pub fn from_bytes(input: &[u8]) -> Self {
                let text = Sha256::digest(input)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                Self { text }
            }
        }
        impl TryFrom<String> for $name {
            type Error = TypeError;

            fn try_from(text: String) -> Result<Self, TypeError> {
                // 快照和构建输入分别以 SHA-256 的 64 位小写十六进制文本标识。
                if text.len() != 64
                    || !text
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return type_error::$error.fail();
                }
                Ok(Self { text })
            }
        }
    };
}

hex_id!(SnapshotId, InvalidSnapshotId2);
hex_id!(InputHash, InvalidInputHash2);

#[must_use]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContentAddress {
    text: String,
}
text_value!(ContentAddress);

impl TryFrom<String> for ContentAddress {
    type Error = TypeError;

    fn try_from(text: String) -> Result<Self, TypeError> {
        // CA 为外部 Nix 协议的单个标记。保持原文，不推断它未声明的归档属性。
        if text.is_empty() || text.contains(char::is_control) || text.contains(char::is_whitespace)
        {
            return type_error::InvalidCa2.fail();
        }
        Ok(Self { text })
    }
}

/// 只接受实际支持的 Nix 归档压缩方式。未压缩在内存中统一为 None。
#[must_use]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    Xz,
    Zstd,
    Bzip2,
    Gzip,
    Lzip,
    Lz4,
    Brotli,
}

impl Compression {
    pub fn parse(text: &str) -> Result<Option<Self>, TypeError> {
        match text {
            "none" => Ok(None),
            "xz" => Ok(Some(Self::Xz)),
            "zstd" => Ok(Some(Self::Zstd)),
            "bzip2" => Ok(Some(Self::Bzip2)),
            "gzip" => Ok(Some(Self::Gzip)),
            "lzip" => Ok(Some(Self::Lzip)),
            "lz4" => Ok(Some(Self::Lz4)),
            "brotli" => Ok(Some(Self::Brotli)),
            _ => type_error::InvalidCompression2 {
                value: text.to_owned(),
            }
            .fail(),
        }
    }
}

impl Deref for Compression {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Xz => "xz",
            Self::Zstd => "zstd",
            Self::Bzip2 => "bzip2",
            Self::Gzip => "gzip",
            Self::Lzip => "lzip",
            Self::Lz4 => "lz4",
            Self::Brotli => "brotli",
        }
    }
}

impl fmt::Display for Compression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self)
    }
}

macro_rules! digest_value {
    ($name:ident) => {
        #[must_use]
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct $name {
            text: String,
        }
        text_value!($name);
        impl TryFrom<String> for $name {
            type Error = TypeError;

            fn try_from(text: String) -> Result<Self, TypeError> {
                let digest = NarDigest::parse(&text)?;
                // v10 分片描述符只接受小写摘要，避免校验过的字节与落盘不符。
                if digest.as_str() != text {
                    return type_error::NonCanonicalDigest2.fail();
                }
                Ok(Self {
                    text: digest.into_inner(),
                })
            }
        }
        impl $name {
            pub(crate) fn bytes_sha256(&self) -> [u8; 32] {
                digest_bytes(&self.text)
            }
        }
    };
}

digest_value!(ShardBlobDigest);
digest_value!(ShardMerkleHash);

impl NarDigest {
    pub fn bytes_sha256(&self) -> [u8; 32] {
        digest_bytes(self.as_str())
    }
}

// 仅此模块内经过规范化的 SHA-256 可进入解码步骤。
fn digest_bytes(value: &str) -> [u8; 32] {
    let mut bytes = [0; 32];
    let hex = &value["sha256:".len()..];
    for (byte, pair) in bytes.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        let text = str::from_utf8(pair).expect("已规范化为 ASCII");
        *byte = u8::from_str_radix(text, 16).expect("规范化的 SHA-256 字节");
    }
    bytes
}
