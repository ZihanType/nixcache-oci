//! 同一正文的 HEAD 和受控清单的 GET 互不替代。只有明确的缺失能作为后续复核依据。
use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
};

use futures_util::{StreamExt, stream};
use nixcache_core::{NarDigest, StoreHash};
use nixcache_ghcr::{OciClient, OciError, ReqwestTransport, TokenError, TransportError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use self::Status::*;
use crate::{BuilderError, production::Entries, progress::Progress, round::VERIFY_CONCURRENCY};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct ManagedArchive {
    pub compressed_size: u64,
    pub manifest_digest: NarDigest,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Status {
    Present,
    Missing,
    Authentication,
    Timeout,
    Transient,
    Conflict,
}

pub(super) fn classify(error: &OciError) -> Status {
    use OciError::*;
    match error {
        BlobNotFound { .. } => Missing,
        BlobCheckFailed(status)
        | BlobDownloadFailed(status)
        | ManifestPushFailed(status)
        | ManifestFetchFailed(status)
        | Token(TokenError::ExchangeFailed { status, .. })
        | Transport(TransportError::HttpStatus { status, .. }) => match status.as_u16() {
            401 | 403 => Authentication,
            // HTTP 请求超时、网关超时和 Cloudflare 的连接、响应超时。
            408 | 504 | 522 | 524 => Timeout,
            _ => Transient,
        },
        AuthenticationFailed { .. }
        | AuthChallengeInvalid { .. }
        | InsufficientPermission { .. }
        | Token(_) => Authentication,
        Transport(TransportError::Timeout { .. }) => Timeout,
        InvalidDescriptor { .. }
        | DigestMismatch { .. }
        | HeaderDigestMismatch { .. }
        | SizeMismatch { .. }
        | SizeLimitExceeded { .. }
        | InvalidUtf8Manifest(_)
        | Json(_)
        | Core(_) => Conflict,
        _ => Transient,
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) struct Fault {
    #[serde(flatten)]
    pub expected: ManagedArchive,
    pub blob: Status,
    pub manifest: Status,
}

/// 仅写入加密附件。修复需要独立核对目标和快照，并重新检查 GHCR 当前实物。
#[derive(Debug, Clone, Error, Deserialize, Serialize)]
#[error("原快照归档核对失败")]
#[serde(deny_unknown_fields)]
pub(super) struct Evidence {
    pub repo: String,
    pub run: u64,
    pub round: u64,
    pub snapshot_digest: String,
    pub frozen_at: i64,
    pub level: String,
    pub faults: BTreeMap<StoreHash, Fault>,
}

impl ManagedArchive {
    pub(super) async fn blob(
        &self,
        oci: &OciClient<ReqwestTransport>,
        digest: &NarDigest,
    ) -> Status {
        match oci.blobs().head_size(digest.as_str()).await {
            Ok(Some(actual)) if actual == self.compressed_size => Present,
            Ok(Some(_)) => Conflict,
            Ok(None) => Missing,
            Err(error) => classify(&error),
        }
    }

    pub(super) async fn manifest(
        &self,
        oci: &OciClient<ReqwestTransport>,
        hash: &StoreHash,
        digest: &NarDigest,
        key: &str,
    ) -> Status {
        match oci
            .paths()
            .present(hash, digest, &self.manifest_digest, key)
            .await
        {
            Ok(true) => Present,
            Ok(false) => Missing,
            Err(error) => classify(&error),
        }
    }
}

impl Evidence {
    pub(super) fn new(
        repo: String,
        run: u64,
        round: u64,
        snapshot_digest: String,
        frozen_at: i64,
        level: &'static str,
    ) -> Self {
        Self {
            repo,
            run,
            round,
            snapshot_digest,
            frozen_at,
            level: level.to_owned(),
            faults: BTreeMap::new(),
        }
    }

    pub(super) async fn inspect(
        &mut self,
        oci: &OciClient<ReqwestTransport>,
        key: &str,
        archives: &BTreeMap<StoreHash, ManagedArchive>,
        entries: &Entries,
        stats: &mut Value,
    ) {
        // 两组请求独立推进，慢速 HEAD 不能阻塞逐路径验签。即使失败仍收齐两类诊断。
        let mut seen = HashSet::new();
        let blobs = stream::iter(archives.iter().filter_map(|(hash, expected)| {
            let digest = &entries[hash].nar_digest;
            seen.insert(digest).then_some((digest, expected))
        }))
        .map(|(digest, expected)| async move { (digest, expected.blob(oci, digest).await) })
        .buffer_unordered(VERIFY_CONCURRENCY)
        .collect::<BTreeMap<_, _>>();
        let manifests = stream::iter(archives)
            .map(|(hash, expected)| async move {
                let digest = &entries[hash].nar_digest;
                Ok::<_, Infallible>((hash, expected.manifest(oci, hash, digest, key).await))
            })
            .buffer_unordered(VERIFY_CONCURRENCY);
        let progress = Progress::default();
        let (blobs, Ok(manifests)) = tokio::join!(
            blobs,
            progress.collect("逐路径核对受控清单", archives.len(), manifests)
        );
        stats["blobChecks"] = json!(blobs.len());
        stats["manifestChecks"] = json!(manifests.len());
        for (hash, manifest) in manifests {
            let blob = blobs[&entries[hash].nar_digest];
            if blob != Present || manifest != Present {
                self.faults.insert(
                    hash.clone(),
                    Fault {
                        expected: archives[hash].clone(),
                        blob,
                        manifest,
                    },
                );
            }
        }
    }

    pub(super) fn download_error(
        &mut self,
        digest: &NarDigest,
        archives: &BTreeMap<StoreHash, ManagedArchive>,
        entries: &Entries,
        error: &BuilderError,
    ) {
        self.blob_error(digest, archives, entries, download_status(error));
    }

    pub(super) fn blob_error(
        &mut self,
        digest: &NarDigest,
        archives: &BTreeMap<StoreHash, ManagedArchive>,
        entries: &Entries,
        blob: Status,
    ) {
        for (hash, expected) in archives {
            if entries[hash].nar_digest == *digest {
                self.faults.insert(
                    hash.clone(),
                    Fault {
                        expected: expected.clone(),
                        blob,
                        manifest: Present,
                    },
                );
            }
        }
    }

    pub(super) fn ensure_clean(&self, entries: &Entries, stats: &mut Value) -> Result<(), Self> {
        if self.faults.is_empty() {
            return Ok(());
        }
        // 诊断逐路径保留。公开计量按正文摘要和路径清单两个独立范围统计。
        let bodies: BTreeMap<_, _> = self
            .faults
            .iter()
            .map(|(hash, fault)| (&entries[hash].nar_digest, fault.blob))
            .collect();
        let count = |status| {
            bodies
                .values()
                .copied()
                .chain(self.faults.values().map(|fault| fault.manifest))
                .filter(|s| *s == status)
                .count()
        };
        stats["faults"] = json!({
            "missing": count(Missing),
            "authentication": count(Authentication),
            "timeout": count(Timeout),
            "transient": count(Transient),
            "conflict": count(Conflict),
        });
        println!("{stats}");
        Err(self.clone())
    }
}

pub(super) fn download_status(error: &BuilderError) -> Status {
    // StreamReader 用 io::Error 包装底层 OCI 故障，解压或原始内容校验失败单列冲突。
    match error {
        BuilderError::Oci(error) => classify(error),
        BuilderError::Io(error) => error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<OciError>())
            .map_or(Conflict, classify),
        _ => Conflict,
    }
}
