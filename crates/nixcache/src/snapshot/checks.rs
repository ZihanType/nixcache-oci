//! 同一正文的 HEAD 和受控清单的 GET 互不替代。只有明确的缺失能作为后续复核依据。
use std::{collections::BTreeMap, convert::Infallible};

use futures_util::{StreamExt, stream};
use nixcache_core::NarDigest;
use nixcache_ghcr::{OciClient, OciError, ReqwestTransport, TokenError, TransportError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use self::Status::*;
use crate::{BuilderError, progress::Progress, round::VERIFY_CONCURRENCY};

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
    pub faults: BTreeMap<NarDigest, Fault>,
}

#[derive(Clone, Copy)]
enum Check {
    Blob,
    Manifest,
}

impl ManagedArchive {
    async fn check(
        &self,
        oci: &OciClient<ReqwestTransport>,
        digest: &NarDigest,
        check: Check,
    ) -> Status {
        match check {
            Check::Blob => match oci.blobs().head_size(digest.as_str()).await {
                Ok(Some(actual)) if actual == self.compressed_size => Present,
                Ok(Some(_)) => Conflict,
                Ok(None) => Missing,
                Err(error) => classify(&error),
            },
            Check::Manifest => match oci
                .retention()
                .present_manifest(digest, self.compressed_size, &self.manifest_digest)
                .await
            {
                Ok(true) => Present,
                Ok(false) => Missing,
                Err(error) => classify(&error),
            },
        }
    }

    pub(super) async fn inspect(
        &self,
        oci: &OciClient<ReqwestTransport>,
        digest: &NarDigest,
    ) -> (Status, Status) {
        tokio::join!(
            self.check(oci, digest, Check::Blob),
            self.check(oci, digest, Check::Manifest)
        )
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
        archives: &BTreeMap<NarDigest, ManagedArchive>,
        stats: &mut Value,
    ) {
        // 每份归档仍有两项独立检查，共享原来的在途请求预算。慢响应只占一个槽，
        // 不再阻塞下一份归档的独立检查。任一失败仍须收完全部结果。
        let kinds = [Check::Blob, Check::Manifest];
        let total = archives.len() * kinds.len();
        let checks = stream::iter(archives.iter().flat_map(|(digest, expected)| {
            kinds.map(|kind| async move {
                let status = expected.check(oci, digest, kind).await;
                Ok::<_, Infallible>((digest, expected, kind, status))
            })
        }))
        .buffer_unordered(VERIFY_CONCURRENCY * kinds.len());
        let Ok(completed) = Progress::default()
            .collect("核对私有归档与受控清单", total, checks)
            .await;
        let mut blobs = 0;
        let mut manifests = 0;
        for (digest, expected, kind, status) in completed {
            match kind {
                Check::Blob => blobs += 1,
                Check::Manifest => manifests += 1,
            }
            if status != Present {
                let fault = self.faults.entry(digest.clone()).or_insert_with(|| Fault {
                    expected: expected.clone(),
                    blob: Present,
                    manifest: Present,
                });
                match kind {
                    Check::Blob => fault.blob = status,
                    Check::Manifest => fault.manifest = status,
                }
            }
        }
        stats["blobChecks"] = json!(blobs);
        stats["manifestChecks"] = json!(manifests);
    }

    pub(super) fn download_error(
        &mut self,
        digest: &NarDigest,
        expected: &ManagedArchive,
        error: &BuilderError,
    ) {
        let blob = download_status(error);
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
