//! 使用已有的 Nix 缓存签名密钥签署独立路径绑定，私钥内容不进入回执或错误信息。
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::signature::{Ed25519KeyPair, KeyPair};
use tokio::fs::read_to_string;
use zeroize::Zeroizing;

use crate::{BuilderError, retention::invalid};

pub(crate) struct PathSigner {
    name: String,
    pair: Ed25519KeyPair,
    pub(crate) public_key: String,
}

impl PathSigner {
    pub(crate) async fn load(file: &str) -> Result<Self, BuilderError> {
        let secret = Zeroizing::new(read_to_string(file).await?);
        let (name, encoded) = secret
            .trim()
            .split_once(':')
            .filter(|(name, _)| !name.is_empty() && !name.contains(char::is_control))
            .ok_or_else(|| invalid("Nix 私钥格式错误"))?;
        let bytes = Zeroizing::new(STANDARD.decode(encoded)?);
        // Nix 的 Ed25519 私钥由 32 字节种子和 32 字节公钥拼接，必须核实两者匹配。
        let (seed, public) = bytes
            .split_at_checked(32)
            .ok_or_else(|| invalid("Nix 私钥长度错误"))?;
        let pair = Ed25519KeyPair::from_seed_and_public_key(seed, public)
            .map_err(|_| invalid("Nix 签名密钥不匹配"))?;
        let public_key = format!("{name}:{}", STANDARD.encode(pair.public_key().as_ref()));
        Ok(Self {
            name: name.into(),
            pair,
            public_key,
        })
    }

    pub(crate) fn sign(&self, message: &str) -> String {
        let signature = self.pair.sign(message.as_bytes());
        format!("{}:{}", self.name, STANDARD.encode(signature.as_ref()))
    }
}
