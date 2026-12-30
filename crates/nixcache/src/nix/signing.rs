//! 使用已有的 Nix 缓存签名密钥签署独立路径绑定，私钥内容不进入回执或错误信息。
use base64::{Engine, engine::general_purpose::STANDARD};
use error2::prelude::*;
use nixcache_core::{NixSignature, PublicKey};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::path::Path;
use tokio::fs::read_to_string;
use zeroize::Zeroizing;

use crate::{BuilderError, validation::ExportError};

pub(crate) struct PathSigner {
    pair: Ed25519KeyPair,
    public_key: PublicKey,
}

impl PathSigner {
    pub(crate) fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    pub(crate) async fn load(file: &Path) -> Result<Self, BuilderError> {
        let secret = Zeroizing::new(read_to_string(file).await?);
        let (name, encoded) = secret
            .trim()
            .split_once(':')
            .filter(|(name, _)| {
                !name.is_empty()
                    && !name.contains(char::is_control)
                    && !name.contains(char::is_whitespace)
            })
            .ok_or(BuilderError::Export(ExportError::PrivateKeyFormat))?;
        let bytes = Zeroizing::new(STANDARD.decode(encoded)?);
        // Nix 的 Ed25519 私钥由 32 字节种子和 32 字节公钥拼接，必须核实两者匹配。
        let (seed, public) = bytes
            .split_at_checked(32)
            .ok_or(BuilderError::Export(ExportError::PrivateKeyLength))?;
        let pair = Ed25519KeyPair::from_seed_and_public_key(seed, public)
            .map_err(|_| BuilderError::Export(ExportError::KeyMismatch))?;
        let public_key = format!("{name}:{}", STANDARD.encode(pair.public_key().as_ref()));
        Ok(Self {
            pair,
            public_key: public_key.parse().attach()?,
        })
    }

    pub(crate) fn sign(&self, message: &str) -> NixSignature {
        let signature = self.pair.sign(message.as_bytes());
        self.public_key.signature(
            signature
                .as_ref()
                .try_into()
                .expect("Ed25519 签名固定为 64 字节"),
        )
    }
}
