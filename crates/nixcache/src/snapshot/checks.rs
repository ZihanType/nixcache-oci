//! 同一正文的 HEAD 和受控清单的 GET 互不替代。只有明确的缺失能作为后续复核依据。
use std::{collections::BTreeMap, convert::Infallible};

use futures_util::{StreamExt, stream};
use nixcache_core::NarDigest;
use nixcache_ghcr::{OciClient, OciError, ReqwestTransport, TokenError, TransportError};
use serde::Serialize;
use serde_json::{Value, json};
use thiserror::Error;

use self::Status::*;
use crate::{BuilderError, progress::Progress, round::VERIFY_CONCURRENCY};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ManagedArchive {
    pub compressed_size: u64,
    pub manifest_digest: NarDigest,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize)]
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

#[derive(Debug, Clone, Serialize)]
struct Fault {
    #[serde(flatten)]
    expected: ManagedArchive,
    blob: Status,
    manifest: Status,
}

/// 仅写入加密附件。修复需要独立核对目标和快照，并重新检查 GHCR 当前实物。
#[derive(Debug, Clone, Error, Serialize)]
#[error("原快照归档核对失败")]
pub(super) struct Evidence {
    repo: String,
    run: u64,
    round: u64,
    snapshot_digest: String,
    frozen_at: i64,
    level: &'static str,
    faults: BTreeMap<NarDigest, Fault>,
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
            level,
            faults: BTreeMap::new(),
        }
    }

    pub(super) async fn inspect(
        &mut self,
        oci: &OciClient<ReqwestTransport>,
        archives: &BTreeMap<NarDigest, ManagedArchive>,
        stats: &mut Value,
    ) {
        // 以归档为单位限制并发，任一失败都要收完其余检查，避免修复时遗漏独立故障。
        let total = archives.len();
        let checks = stream::iter(archives)
            .map(|(digest, expected)| async move {
                let blobs = oci.blobs();
                let retention = oci.retention();
                let size = expected.compressed_size;
                let (body, manifest) = tokio::join!(
                    blobs.head_size(digest.as_str()),
                    retention.present_manifest(digest, size, &expected.manifest_digest),
                );
                let blob = match body {
                    Ok(Some(actual)) if actual == size => Present,
                    Ok(Some(_)) => Conflict,
                    Ok(None) => Missing,
                    Err(error) => classify(&error),
                };
                let manifest = match manifest {
                    Ok(true) => Present,
                    Ok(false) => Missing,
                    Err(error) => classify(&error),
                };
                Ok::<_, Infallible>((digest, expected, blob, manifest))
            })
            .buffer_unordered(VERIFY_CONCURRENCY);
        let Ok(completed) = Progress::default()
            .collect("核对私有归档与受控清单", total, checks)
            .await;
        stats["blobChecks"] = json!(completed.len());
        stats["manifestChecks"] = json!(completed.len());
        for (digest, expected, blob, manifest) in completed {
            if blob != Present || manifest != Present {
                self.faults.insert(
                    digest.clone(),
                    Fault {
                        expected: expected.clone(),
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
        expected: &ManagedArchive,
        error: &BuilderError,
    ) {
        // StreamReader 用 io::Error 包装底层 OCI 故障，解压或原始内容校验失败单列冲突。
        let blob = match error {
            BuilderError::Oci(error) => classify(error),
            BuilderError::Io(error) => error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<OciError>())
                .map_or(Conflict, classify),
            _ => Conflict,
        };
        self.blob_error(digest, expected, blob);
    }

    pub(super) fn blob_error(
        &mut self,
        digest: &NarDigest,
        expected: &ManagedArchive,
        blob: Status,
    ) {
        self.faults.insert(
            digest.clone(),
            Fault {
                expected: expected.clone(),
                blob,
                manifest: Present,
            },
        );
    }

    pub(super) fn ensure_clean(&self, stats: &mut Value) -> Result<(), Self> {
        if self.faults.is_empty() {
            return Ok(());
        }
        let count = |status| {
            self.faults
                .values()
                .flat_map(|fault| [fault.blob, fault.manifest])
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
