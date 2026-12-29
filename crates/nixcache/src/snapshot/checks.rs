//! 同一正文的 HEAD 和受控清单的 GET 互不替代。只有明确的缺失能作为后续复核依据。
use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
};

use super::{Faults, Level, Stats};
use futures_util::{StreamExt, stream};
use nixcache_core::{NarDigest, RunAttempt, RunId, StoreHash};
use nixcache_ghcr::{
    CompressionError as ZstdError, ContentDigest, OciClient, OciError, ReqwestTransport,
    TokenError, TransportError,
};
use serde::{Deserialize, Serialize};
use serde_json::to_string;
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

fn http_status(status: u16) -> Status {
    match status {
        401 | 403 => Authentication,
        // 请求超时、网关超时和上游连接或响应超时。
        408 | 504 | 522 | 524 => Timeout,
        _ => Transient,
    }
}

pub(super) fn classify(error: &OciError) -> Status {
    use OciError::*;
    match error {
        BlobNotFound { .. } => Missing,
        PackageRequest(failure) => http_status(failure.status().as_u16()),
        BlobCheckFailed(status)
        | BlobDownloadFailed(status)
        | ManifestPushFailed(status)
        | ManifestFetchFailed(status)
        | Token(TokenError::ExchangeFailed { status, .. })
        | Transport(TransportError::HttpStatus { status, .. }) => http_status(status.as_u16()),
        AuthenticationFailed { .. } | AuthChallengeInvalid { .. } | Token(_) => Authentication,
        Transport(TransportError::Timeout { .. }) => Timeout,
        InvalidDescriptor(_)
        | DigestMismatch { .. }
        | HeaderDigestMismatch { .. }
        | InvalidDigestHeader { .. }
        | Transport(TransportError::ContentLength(_))
        | SizeMismatch { .. }
        | SizeLimitExceeded { .. }
        | InvalidUtf8Manifest(_)
        | Compression(
            ZstdError::Decode(_)
            | ZstdError::EmptyBuffer
            | ZstdError::InvalidMagic { .. }
            | ZstdError::OutputLimitExceeded { .. },
        )
        | Json(_)
        | Core(_) => Conflict,
        InvalidEndpoint(_)
        | DeletionVerificationFailed { .. }
        | PaginationFailed { .. }
        | InvalidRegistry
        | InvalidRepository
        | PackageUnverified(_)
        | BlobUploadFailed(_)
        | IndexNotVisible { .. }
        | UploadDigestUnavailable
        | UploadLocationMissing
        | UnsupportedMediaType(_)
        | Compression(ZstdError::Encode(_))
        | Io(_)
        | Transport(_) => Transient,
        AuthenticationNotReplayable { .. } => Authentication,
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) struct Fault {
    #[serde(flatten)]
    pub expected: ManagedArchive,
    pub blob: Status,
    pub observed_size: Option<u64>,
    pub blob_cause: Option<String>,
    pub manifest_cause: Option<String>,
    pub manifest: Status,
}

/// 仅写入加密附件。修复需要独立核对目标和快照，并重新检查 GHCR 当前实物。
#[derive(Debug, Clone, Error, Deserialize, Serialize)]
#[error("原快照归档核对失败 {faults:?}")]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub repo: String,
    pub run: RunId,
    pub round: RunAttempt,
    pub snapshot_digest: String,
    pub frozen_at: i64,
    pub(super) level: Level,
    pub(super) faults: BTreeMap<StoreHash, Fault>,
}

impl ManagedArchive {
    pub(super) async fn blob(
        &self,
        oci: &OciClient<ReqwestTransport>,
        digest: &NarDigest,
    ) -> Status {
        self.observe_blob(oci, digest).await.0
    }

    async fn observe_blob(
        &self,
        oci: &OciClient<ReqwestTransport>,
        digest: &NarDigest,
    ) -> (Status, Option<u64>, Option<String>) {
        match oci.blobs().head_size(&ContentDigest::from(digest)).await {
            Ok(Some(actual)) if actual == self.compressed_size => (Present, Some(actual), None),
            Ok(Some(n)) => (Conflict, Some(n), None),
            Ok(None) => (Missing, None, None),
            Err(error) => (classify(&error), None, Some(error.to_string())),
        }
    }

    pub(super) async fn manifest(
        &self,
        oci: &OciClient<ReqwestTransport>,
        hash: &StoreHash,
        digest: &NarDigest,
        key: &str,
    ) -> Status {
        self.observe_manifest(oci, hash, digest, key).await.0
    }

    async fn observe_manifest(
        &self,
        oci: &OciClient<ReqwestTransport>,
        hash: &StoreHash,
        digest: &NarDigest,
        key: &str,
    ) -> (Status, Option<String>) {
        match oci
            .paths()
            .present(hash, digest, &self.manifest_digest, key)
            .await
        {
            Ok(true) => (Present, None),
            Ok(false) => (Missing, None),
            Err(error) => (classify(&error), Some(error.to_string())),
        }
    }
}

impl Evidence {
    pub(super) fn repairable(&self) -> bool {
        self.faults.values().any(|f| {
            matches!(f.blob, Missing | Conflict) || matches!(f.manifest, Missing | Conflict)
        })
    }
    pub(super) fn new(
        repo: String,
        run: RunId,
        round: RunAttempt,
        snapshot_digest: String,
        frozen_at: i64,
        level: Level,
    ) -> Self {
        Self {
            repo,
            run,
            round,
            snapshot_digest,
            frozen_at,
            level,
            faults: BTreeMap::new(),
        }
    }

    pub(super) async fn inspect(
        &mut self,
        oci: &OciClient<ReqwestTransport>,
        key: &str,
        archives: &BTreeMap<StoreHash, ManagedArchive>,
        entries: &Entries,
        stats: &mut Stats,
    ) {
        // 两组请求独立推进，慢速 HEAD 不能阻塞逐路径验签。即使失败仍收齐两类诊断。
        let mut seen = HashSet::new();
        let blobs = stream::iter(archives.iter().filter_map(|(hash, expected)| {
            let digest = &entries[hash].nar_digest;
            seen.insert(digest).then_some((digest, expected))
        }))
        .map(|(digest, expected)| async move { (digest, expected.observe_blob(oci, digest).await) })
        .buffer_unordered(VERIFY_CONCURRENCY)
        .collect::<BTreeMap<_, _>>();
        let manifests = stream::iter(archives)
            .map(|(hash, expected)| async move {
                let digest = &entries[hash].nar_digest;
                Ok::<_, Infallible>((
                    hash,
                    expected.observe_manifest(oci, hash, digest, key).await,
                ))
            })
            .buffer_unordered(VERIFY_CONCURRENCY);
        let progress = Progress::default();
        let (blobs, Ok(manifests)) = tokio::join!(
            blobs,
            progress.collect("逐路径核对受控清单", archives.len(), manifests)
        );
        stats.timing.blob_checks = blobs.len();
        stats.timing.manifest_checks = manifests.len();
        for (hash, (manifest, manifest_cause)) in manifests {
            let (blob, observed_size, blob_cause) = blobs[&entries[hash].nar_digest].clone();
            if blob != Present || manifest != Present {
                self.faults.insert(
                    hash.clone(),
                    Fault {
                        expected: archives[hash].clone(),
                        blob,
                        manifest,
                        observed_size,
                        blob_cause,
                        manifest_cause,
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
        for (hash, fault) in &mut self.faults {
            if entries[hash].nar_digest == *digest {
                fault.blob_cause = Some(error.to_string());
            }
        }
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
                        observed_size: None,
                        blob_cause: None,
                        manifest_cause: None,
                    },
                );
            }
        }
    }

    pub(super) fn ensure_clean(&self, entries: &Entries, stats: &mut Stats) -> Result<(), Self> {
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
        stats.faults = Some(Faults {
            missing: count(Missing),
            authentication: count(Authentication),
            timeout: count(Timeout),
            transient: count(Transient),
            conflict: count(Conflict),
        });
        println!("{}", to_string(stats).expect("统计只含标量和平台编号"));
        Err(self.clone())
    }
}

pub(super) fn download_status(error: &BuilderError) -> Status {
    use BuilderError::*;
    // 解压器的 I/O 错误表示内容冲突。上游传输错误始终保留 OCI 类型。
    match error {
        Oci(error) => classify(error),
        Io(_)
        | Archive(_)
        | Receipt(_)
        | Production(_)
        | Retention(_)
        | Initialization(_)
        | Rebuild(_)
        | Verification(_)
        | Export(_)
        | Artifact(_)
        | Inventory(_)
        | Report(_)
        | Metrics(_)
        | Flake(_)
        | Server(_)
        | Nix(_)
        | NarInfo(_)
        | Compression(_)
        | Signing(_)
        | Core(_)
        | Cli(_)
        | InitPackagePublic { .. }
        | InitPackageInternal { .. }
        | InitVisibilityUnavailable { .. }
        | Join(_)
        | Json(_) => Conflict,
    }
}
