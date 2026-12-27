//! 受信工作流用 OIDC 的自定义受众绑定本次用途和已核实的构建输入。
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::IndexEntry;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildIdentity {
    pub repo: String,
    pub run_id: String,
    pub run_attempt: String,
    pub input_hash: String,
    pub source_ref: Option<String>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl BuildIdentity {
    pub fn input_hash(input: &[u8]) -> String {
        hex(&Sha256::digest(input))
    }

    pub fn audience(&self, origin: &str, purpose: &str) -> String {
        let mut hash = Sha256::new();
        // 对字段逐一编码长度，避免分支名等可变输入混淆字段边界。
        for field in [
            origin,
            &self.repo,
            &self.run_id,
            &self.run_attempt,
            &self.input_hash,
            self.source_ref.as_deref().unwrap_or_default(),
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        format!("nixcache:{purpose}:{}", hex(&hash.finalize()))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProductionIndex {
    pub entries: Vec<IndexEntry>,
}
