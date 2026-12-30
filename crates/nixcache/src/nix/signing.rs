//! 使用已有的 Nix 缓存签名密钥签署独立路径绑定，私钥内容不进入回执或错误信息。
use crate::error::builder_error;
use crate::validation::export_error;
use base64::{Engine, engine::general_purpose::STANDARD};
use error2::prelude::*;
use nixcache_core::error::core_error;
use nixcache_core::{NixSignature, PublicKey};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::path::Path;
use tokio::fs::read_to_string;
use zeroize::Zeroizing;

use crate::BuilderError;

pub(crate) struct PathSigner {
    pair: Ed25519KeyPair,
    public_key: PublicKey,
}

impl PathSigner {
    pub(crate) fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    pub(crate) async fn load(file: &Path) -> Result<Self, BuilderError> {
        let secret = Zeroizing::new(read_to_string(file).await.context(builder_error::Io2)?);
        let (name, encoded) = secret
            .trim()
            .split_once(':')
            .filter(|(name, _)| {
                !name.is_empty()
                    && !name.contains(char::is_control)
                    && !name.contains(char::is_whitespace)
            })
            .ok_or(
                export_error::PrivateKeyFormat2
                    .build()
                    .context(builder_error::Export2),
            )?;
        let bytes = Zeroizing::new(STANDARD.decode(encoded).context(builder_error::Signing2)?);
        // Nix 的 Ed25519 私钥由 32 字节种子和 32 字节公钥拼接，必须核实两者匹配。
        let (seed, public) = bytes.split_at_checked(32).ok_or(
            export_error::PrivateKeyLength2
                .build()
                .context(builder_error::Export2),
        )?;
        let pair = Ed25519KeyPair::from_seed_and_public_key(seed, public).map_err(|_| {
            export_error::KeyMismatch2
                .build()
                .context(builder_error::Export2)
        })?;
        let public_key = format!("{name}:{}", STANDARD.encode(pair.public_key().as_ref()));
        Ok(Self {
            pair,
            public_key: public_key
                .parse()
                .context(core_error::Type2)
                .context(builder_error::Core2)?,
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
