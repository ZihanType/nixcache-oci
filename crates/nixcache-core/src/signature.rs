//! Nix 指纹与 Ed25519 校验，可信公钥由调用方独立配置。
use std::{num::NonZeroU64, sync::LazyLock};

use base64::{Engine, engine::general_purpose::STANDARD};
use error2::prelude::*;
use ring::signature::{ED25519, UnparsedPublicKey};

use crate::{
    NIX_BASE32_ALPHABET, NixHash, NixSignature, PublicKey, StoreBasename, StoreHash, StorePath,
    TypeError, error::type_error,
};

// Nix 手册 trusted-public-keys 的默认公钥。信任根不能由外部缓存或回执提供。
// https://nix.dev/manual/nix/stable/command-ref/conf-file.html#conf-trusted-public-keys
pub static OFFICIAL_KEY: LazyLock<PublicKey> = LazyLock::new(|| {
    "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="
        .parse()
        .expect("固定 Nix 官方公钥")
});

// Nix 的指纹始终使用小端位序的 nix32。SHA-256 为 256 位，最高一组只占一位。
/// `None` 表示无法得到规范的摘要字符串，要求区分格式错误的入口使用 parse_nix32。
pub fn nix32(hash: &str) -> Option<String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "这里只尝试识别可用的摘要，输入校验使用返回具体错误的 parse_nix32"
    )]
    let normalized = parse_nix32(hash).ok();
    normalized
}

pub(crate) fn parse_nix32(hash: &str) -> Result<String, TypeError> {
    let bytes = if let Some(sri) = hash.strip_prefix("sha256-") {
        STANDARD
            .decode(sri)
            .map_err(|_| type_error::NixHashInvalidEncoding2.build())?
    } else {
        let text = hash.strip_prefix("sha256:").ok_or_else(|| {
            type_error::NixHashInvalidAlgorithm2 {
                algorithm: hash.split([':', '-']).next().unwrap_or_default().to_owned(),
            }
            .build()
        })?;
        if text.len() == 52 {
            for (index, byte) in text.bytes().enumerate() {
                if (index == 0 && byte > b'1') || !NIX_BASE32_ALPHABET.contains(&byte) {
                    return type_error::NixHashInvalidChar2 {
                        char: char::from(byte),
                        index,
                    }
                    .fail();
                }
            }
            return Ok(text.to_owned());
        }
        if text.len() != 64 {
            return type_error::NixHashInvalidLength2 {
                expected: "52 Nix base32 or 64 lowercase hexadecimal characters",
                actual: text.len(),
            }
            .fail();
        }
        for (index, byte) in text.bytes().enumerate() {
            if !byte.is_ascii_digit() && !(b'a'..=b'f').contains(&byte) {
                return type_error::NixHashInvalidChar2 {
                    char: char::from(byte),
                    index,
                }
                .fail();
            }
        }
        text.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let digits = str::from_utf8(pair)
                    .map_err(|_| type_error::NixHashInvalidEncoding2.build())?;
                u8::from_str_radix(digits, 16)
                    .map_err(|_| type_error::NixHashInvalidEncoding2.build())
            })
            .collect::<Result<Vec<_>, _>>()
            .attach()?
    };
    if bytes.len() != 32 {
        return type_error::NixHashInvalidEncoding2.fail();
    }
    Ok((0..256usize)
        .step_by(5)
        .rev()
        .map(|bit| {
            // 每组起点按字节和字节内的低三位定位，最后一字节后补零。
            let tail = &bytes[bit >> 3..];
            let word = u16::from_le_bytes([tail[0], tail.get(1).copied().unwrap_or(0)]);
            char::from(NIX_BASE32_ALPHABET[usize::from((word >> (bit & 7)) & 31)])
        })
        .collect())
}

/// 跨平台合并只能使用生成 Nix 指纹时同一条路径的键。
#[derive(Debug, Clone, Eq, PartialEq)]
#[must_use]
pub struct ContentFingerprint {
    hash: StoreHash,
    message: String,
}
impl ContentFingerprint {
    pub fn new(
        path: &StorePath,
        hash: &NixHash,
        size: NonZeroU64,
        refs: &[impl AsRef<StoreBasename>],
    ) -> Self {
        Self {
            hash: path.hash().clone(),
            message: fingerprint(path, hash, size, refs),
        }
    }

    pub fn hash(&self) -> &StoreHash {
        &self.hash
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}
impl std::ops::Deref for ContentFingerprint {
    type Target = str;

    fn deref(&self) -> &str {
        self.message()
    }
}

/// 指纹的字段和分隔符由 Nix 规定。调用方可以提供完整引用或已解析的基名。
pub fn fingerprint(
    path: &StorePath,
    hash: &NixHash,
    size: NonZeroU64,
    refs: &[impl AsRef<StoreBasename>],
) -> String {
    let mut refs = refs
        .iter()
        .map(|reference| reference.as_ref().to_path().to_string())
        .collect::<Vec<_>>();
    refs.sort_unstable();
    refs.dedup();
    format!("1;{path};sha256:{};{size};{}", hash.nix32(), refs.join(","))
}

/// `None` 表示没有任何签名与给定公钥及消息匹配，是否要求签名由调用方决定。
pub fn verify_signature<'a>(
    key: &PublicKey,
    message: &str,
    sigs: &'a [NixSignature],
) -> Option<&'a NixSignature> {
    let pk = UnparsedPublicKey::new(&ED25519, key.decoded());
    sigs.iter().find(|sig| {
        sig.name() == key.name() && pk.verify(message.as_bytes(), sig.decoded()).is_ok()
    })
}
