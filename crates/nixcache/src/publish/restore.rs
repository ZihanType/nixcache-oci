//! 补传只有构建代理能够发起。诊断只反映本次会话，永远不能作为下一次恢复的授权。
use std::{collections::HashMap, path::Path};

use nixcache_core::{
    NarDigest, StoreHash,
    metadata::{ArchiveProof, Published, Restore},
};
use nixcache_ghcr::BlobTransfer;
use serde_json::json;
use tokio::process::Command;

use super::{
    PreparedPublication,
    PublishError::{self, Integrity},
    Publisher, archive_error, save_private, verify_uploaded,
};

pub(super) struct Attempt {
    original: NarDigest,
    transfer: BlobTransfer,
    selected: Option<NarDigest>,
}

impl Publisher {
    pub(super) async fn check_original(
        &self,
        proof: &ArchiveProof,
        transfer: &BlobTransfer,
    ) -> Result<Option<PreparedPublication>, PublishError> {
        let original = &proof.archive;
        let entry = &original.entry;
        let hash = entry.store_hash().ok_or(Integrity)?;
        let digest = &entry.nar_digest;
        self.restores
            .lock()
            .map_err(|_| Integrity)?
            .entry(hash)
            .or_insert_with(|| Attempt {
                original: digest.clone(),
                transfer: transfer.clone(),
                selected: None,
            });

        // path-info 反映 Store 登记值。补传前从当前 Store 重读正文并按固定公钥验签，
        // 防止本地损坏的内容被当成不同压缩版本发出。
        let verified = Command::new("nix")
            .args([
                "store",
                "verify",
                "--offline",
                "--sigs-needed",
                "1",
                "--option",
                "trusted-public-keys",
                &self.key,
                &entry.narinfo_meta.store_path,
            ])
            .output()
            .await
            .map_err(|_| Integrity)?;
        if !verified.status.success() {
            return Err(Integrity);
        }
        // 已发出正文但响应丢失时沿用正常的重导出检查，保留本机签名与上传事实。
        if transfer.sent() {
            return Ok(None);
        }
        // 另一台机器可能已补回原始字节。只有明确缺失才能进入重新压缩。
        let size = entry.narinfo_meta.file_size.ok_or(Integrity)?;
        let retention = self.oci.retention();
        let manifest = retention
            .present_manifest(digest, size, &original.manifest_digest)
            .await
            .map_err(|e| archive_error(e.into()))?;
        let Some(actual) = self
            .oci
            .blobs()
            .head_size(digest.as_str())
            .await
            .map_err(|e| archive_error(e.into()))?
        else {
            return Ok(None);
        };
        if actual != size {
            return Err(Integrity);
        }
        verify_uploaded(&self.oci, entry)
            .await
            .map_err(archive_error)?;
        if !manifest {
            retention
                .restore_manifest(digest, size, &original.manifest_digest)
                .await
                .map_err(|e| archive_error(e.into()))?;
        }
        Ok(Some(PreparedPublication::Private {
            entry: entry.clone(),
            manifest: original.manifest_digest.clone(),
            restore: Some(Restore {
                original: digest.clone(),
                version: proof.version,
            }),
            uploaded: false,
        }))
    }

    // 及时记录各自的成功结果，避免其他路径失败时将已恢复的路径误记为失败。
    pub(super) fn record_restore(&self, stored: &Published) -> Result<(), PublishError> {
        let hash = stored.entry.store_hash().ok_or(Integrity)?;
        let mut restores = self.restores.lock().map_err(|_| Integrity)?;
        let attempt = restores.get_mut(&hash).ok_or(Integrity)?;
        attempt.selected = Some(stored.entry.nar_digest.clone());
        Ok(())
    }

    // 收尾时补齐此前等待依赖的条目。选定的新摘要、大小和签名仍由 private 提供。
    pub(crate) fn restored(
        &self,
        published: &HashMap<StoreHash, Published>,
    ) -> Result<HashMap<StoreHash, NarDigest>, PublishError> {
        let mut originals = HashMap::new();
        for (hash, attempt) in self.restores.lock().map_err(|_| Integrity)?.iter_mut() {
            if let Some(stored) = published.get(hash) {
                attempt.selected = Some(stored.entry.nar_digest.clone());
                originals.insert(hash.clone(), attempt.original.clone());
            }
        }
        Ok(originals)
    }

    pub(crate) fn save_restores(&self, dir: &Path) -> Result<(), PublishError> {
        let attempts = self.restores.lock().map_err(|_| Integrity)?;
        if attempts.is_empty() {
            return Ok(());
        }
        let mut records = HashMap::new();
        for (hash, attempt) in attempts.iter() {
            let status = match &attempt.selected {
                None => "failed",
                Some(digest) if digest == &attempt.original => "restored",
                Some(_) => "replaced",
            };
            records.insert(
                hash,
                json!({
                    "original": attempt.original, "selected": attempt.selected,
                    "uploaded": attempt.transfer.sent(), "status": status,
                }),
            );
        }
        save_private(&dir.join("restores.json"), &records)
    }
}
