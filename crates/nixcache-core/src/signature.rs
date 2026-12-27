//! 原生客户端和 Worker 共用 Nix 指纹与 Ed25519 校验，信任根由各端独立配置。
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::signature::{ED25519, UnparsedPublicKey};

use crate::{NIX_BASE32_ALPHABET, validate_store_path};

// Nix 手册 trusted-public-keys 的默认公钥。信任根不能由外部缓存或回执提供。
// https://nix.dev/manual/nix/stable/command-ref/conf-file.html#conf-trusted-public-keys
pub const OFFICIAL_KEY: &str = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";

// Nix 的指纹始终使用小端位序的 nix32。SHA-256 为 256 位，最高一组只占一位。
pub fn nix32(hash: &str) -> Option<String> {
    let bytes = if let Some(sri) = hash.strip_prefix("sha256-") {
        STANDARD.decode(sri).ok()?
    } else {
        let text = hash.strip_prefix("sha256:")?;
        if text.len() == 52
            && text.as_bytes()[0] <= b'1'
            && text.bytes().all(|c| NIX_BASE32_ALPHABET.contains(&c))
        {
            return Some(text.to_string());
        }
        if text.len() != 64 || !text.is_ascii() {
            return None;
        }
        (0..64)
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
            .collect::<Option<Vec<_>>>()?
    };
    if bytes.len() != 32 {
        return None;
    }
    Some(
        (0..52)
            .rev()
            .map(|n| {
                let bit = n * 5;
                let word = u16::from_le_bytes([
                    bytes[bit / 8],
                    bytes.get(bit / 8 + 1).copied().unwrap_or(0),
                ]);
                NIX_BASE32_ALPHABET[usize::from((word >> (bit % 8)) & 31)] as char
            })
            .collect(),
    )
}

pub fn fingerprint(path: &str, hash: &str, size: u64, refs: &[String]) -> Option<String> {
    let mut refs = refs
        .iter()
        .map(|s| {
            if s.starts_with("/nix/store/") {
                s.clone()
            } else {
                format!("/nix/store/{s}")
            }
        })
        .collect::<Vec<_>>();
    refs.sort_unstable();
    refs.dedup();
    if size == 0
        || validate_store_path(path).is_err()
        || refs.iter().any(|s| validate_store_path(s).is_err())
    {
        return None;
    }
    Some(format!(
        "1;{path};sha256:{};{size};{}",
        nix32(hash)?,
        refs.join(",")
    ))
}

pub fn verify_signature<'a>(key: &str, message: &str, sigs: &'a [String]) -> Option<&'a str> {
    let (name, encoded) = key.split_once(':')?;
    let pk = UnparsedPublicKey::new(&ED25519, STANDARD.decode(encoded).ok()?);
    sigs.iter()
        .find(|sig| {
            sig.split_once(':').is_some_and(|(prefix, s)| {
                prefix == name
                    && STANDARD
                        .decode(s)
                        .is_ok_and(|sig| pk.verify(message.as_bytes(), &sig).is_ok())
            })
        })
        .map(String::as_str)
}
