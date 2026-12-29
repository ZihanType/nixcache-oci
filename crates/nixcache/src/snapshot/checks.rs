//! 同一正文的 HEAD 和受控清单的 GET 互不替代。只有明确的缺失能作为后续复核依据。
use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
    error::Error as StdError,
    num::NonZeroU64,
};

use super::{Faults, Level, Stats, WorkflowError};
use futures_util::{StreamExt, stream};
use nixcache_core::{FrozenAt, IndexEntry, NarDigest, RunAttempt, RunId, StoreHash};
use nixcache_ghcr::{
    CompressionError as ZstdError, ContentDigest, OciClient, OciError, ReqwestTransport,
    TokenError, TransportError, canonical_repository,
};
use serde::{Deserialize, Serialize};
use serde_json::to_string;
use thiserror::Error;

use self::Status::*;
use crate::{
    BuilderError, progress::Progress, round::VERIFY_CONCURRENCY, validation::ArchiveError,
};

#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManagedArchive {
    compressed_size: NonZeroU64,
    manifest_digest: NarDigest,
    nar_digest: NarDigest,
}

impl TryFrom<&IndexEntry> for ManagedArchive {
    type Error = WorkflowError;

    fn try_from(entry: &IndexEntry) -> Result<Self, Self::Error> {
        Ok(Self {
            compressed_size: entry
                .narinfo_meta
                .file_size
                .and_then(NonZeroU64::new)
                .ok_or(WorkflowError::MissingSize)?,
            manifest_digest: entry
                .manifest
                .as_ref()
                .ok_or(WorkflowError::MissingPathManifest)?
                .digest
                .clone(),
            nar_digest: entry.nar_digest.clone(),
        })
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Status {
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

/// HEAD 实际长度、清单观测和后续传输故障各自保留，缺失不携带伪造的实际长度。
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[must_use]
pub(super) enum Head {
    Measured { observed_size: u64 },
    Failed(Cause),
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[must_use]
pub(super) enum Manifest {
    Present,
    Failed(Cause),
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cause {
    status: Status,
    chain: Vec<String>,
}

impl Cause {
    fn missing() -> Self {
        Self {
            status: Missing,
            chain: Vec::new(),
        }
    }

    fn error(status: Status, error: &dyn StdError) -> Self {
        let mut chain = vec![error.to_string()];
        let mut next = error.source();
        while let Some(source) = next {
            chain.push(source.to_string());
            next = source.source();
        }
        Self { status, chain }
    }

    fn oci(error: &OciError) -> Self {
        Self::error(classify(error), error)
    }
}

/// 区分流式解压校验和验收代理的下载，保留同一正文多次请求的全部失败。
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum DownloadFailure {
    Stream(Cause),
    Proxy(Cause),
}

impl DownloadFailure {
    pub(super) fn proxy(error: &OciError) -> Self {
        Self::Proxy(Cause::oci(error))
    }

    fn status(&self) -> Status {
        match self {
            Self::Stream(cause) | Self::Proxy(cause) => cause.status,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    expected: ManagedArchive,
    head: Head,
    manifest: Manifest,
    downloads: Vec<DownloadFailure>,
}

impl Observation {
    fn blob_status(&self) -> Option<Status> {
        let head = self.expected.head_status(&self.head);
        // 公开统计按摘要只计一次。明确的缺失或冲突可进入独立复核，密文仍保留全部原因。
        head.into_iter()
            .chain(self.downloads.iter().map(DownloadFailure::status))
            .find(|s| matches!(s, Missing | Conflict))
            .or(head)
            .or_else(|| self.downloads.first().map(DownloadFailure::status))
    }

    fn failed(&self) -> bool {
        self.blob_status().is_some() || self.manifest.status().is_some()
    }
}

#[must_use]
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(try_from = "Observation")]
pub(super) struct Fault(Observation);

impl TryFrom<Observation> for Fault {
    type Error = WorkflowError;
    fn try_from(observation: Observation) -> Result<Self, Self::Error> {
        if !observation.failed() {
            return Err(WorkflowError::DiagnosticScope);
        }
        Ok(Self(observation))
    }
}

impl Fault {
    pub(super) fn expected(&self) -> &ManagedArchive {
        &self.0.expected
    }
    pub(super) fn check_body(&self) -> bool {
        matches!(self.0.blob_status(), Some(Missing | Conflict))
    }
    pub(super) fn check_manifest(&self) -> bool {
        matches!(self.0.manifest.status(), Some(Missing | Conflict))
    }
}

#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "IdentityWire")]
pub(super) struct Identity {
    repo: String,
    run: RunId,
    round: RunAttempt,
    snapshot_digest: String,
    frozen_at: FrozenAt,
    level: Level,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentityWire {
    repo: String,
    run: RunId,
    round: RunAttempt,
    snapshot_digest: String,
    frozen_at: FrozenAt,
    level: Level,
}

impl TryFrom<IdentityWire> for Identity {
    type Error = WorkflowError;
    fn try_from(w: IdentityWire) -> Result<Self, Self::Error> {
        Self::try_new(
            w.repo,
            w.run,
            w.round,
            w.snapshot_digest,
            w.frozen_at,
            w.level,
        )
    }
}

impl Identity {
    pub(super) fn try_new(
        repo: String,
        run: RunId,
        round: RunAttempt,
        snapshot_digest: String,
        frozen_at: FrozenAt,
        level: Level,
    ) -> Result<Self, WorkflowError> {
        let repo = canonical_repository(&repo)?;
        // 与构建身份相同，快照标识是原文 SHA-256 的小写十六进制表示。
        if snapshot_digest.len() != 64
            || snapshot_digest
                .bytes()
                .any(|b| !b.is_ascii_hexdigit() || b.is_ascii_uppercase())
        {
            return Err(WorkflowError::SnapshotIdentity);
        }
        Ok(Self {
            repo,
            run,
            round,
            snapshot_digest,
            frozen_at,
            level,
        })
    }

    pub(super) fn run(&self) -> RunId {
        self.run
    }
    pub(super) fn round(&self) -> RunAttempt {
        self.round
    }
    pub(super) fn digest(&self) -> &String {
        &self.snapshot_digest
    }
    pub(super) fn frozen_at(&self) -> FrozenAt {
        self.frozen_at
    }
}

/// 仅写入加密附件。修复需要独立核对目标和快照，并重新检查 GHCR 当前实物。
#[must_use]
#[derive(Debug, Clone, Error, Deserialize, Serialize)]
#[error("原快照归档核对失败 {faults:?}")]
#[serde(try_from = "EvidenceWire")]
pub struct Evidence {
    identity: Identity,
    faults: BTreeMap<StoreHash, Fault>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceWire {
    identity: Identity,
    faults: BTreeMap<StoreHash, Fault>,
}

impl TryFrom<EvidenceWire> for Evidence {
    type Error = WorkflowError;
    fn try_from(wire: EvidenceWire) -> Result<Self, Self::Error> {
        if wire.faults.is_empty() {
            return Err(WorkflowError::DiagnosticScope);
        }
        let mut shared = BTreeMap::new();
        for fault in wire.faults.values() {
            let obs = &fault.0;
            let body = (obs.expected.compressed_size, &obs.head, &obs.downloads);
            if shared
                .insert(&obs.expected.nar_digest, body)
                .is_some_and(|prior| prior != body)
            {
                return Err(WorkflowError::DiagnosticScope);
            }
        }
        Ok(Self {
            identity: wire.identity,
            faults: wire.faults,
        })
    }
}

impl Evidence {
    pub(super) fn identity(&self) -> &Identity {
        &self.identity
    }
    pub(super) fn faults(&self) -> &BTreeMap<StoreHash, Fault> {
        &self.faults
    }
    pub(super) fn repairable(&self) -> bool {
        self.faults
            .values()
            .any(|f| f.check_body() || f.check_manifest())
    }
}

type Registry = OciClient<ReqwestTransport>;

impl ManagedArchive {
    pub(super) fn head_status(&self, head: &Head) -> Option<Status> {
        match head {
            Head::Measured { observed_size } => {
                (*observed_size != self.compressed_size.get()).then_some(Conflict)
            }
            Head::Failed(cause) => Some(cause.status),
        }
    }

    pub(super) async fn observe_blob(&self, oci: &Registry) -> Head {
        match oci
            .blobs()
            .head_size(&ContentDigest::from(&self.nar_digest))
            .await
        {
            Ok(Some(observed_size)) => Head::Measured { observed_size },
            Ok(None) => Head::Failed(Cause::missing()),
            Err(error) => Head::Failed(Cause::oci(&error)),
        }
    }

    pub(super) async fn observe_manifest(
        &self,
        oci: &Registry,
        hash: &StoreHash,
        key: &str,
    ) -> Manifest {
        match oci
            .paths()
            .present(hash, &self.nar_digest, &self.manifest_digest, key)
            .await
        {
            Ok(true) => Manifest::Present,
            Ok(false) => Manifest::Failed(Cause::missing()),
            Err(error) => Manifest::Failed(Cause::oci(&error)),
        }
    }
}

impl Manifest {
    pub(super) fn status(&self) -> Option<Status> {
        match self {
            Self::Present => None,
            Self::Failed(cause) => Some(cause.status),
        }
    }
}

#[must_use]
pub(super) struct Inspection {
    identity: Identity,
    observations: BTreeMap<StoreHash, Observation>,
}

impl Inspection {
    pub(super) async fn inspect(
        identity: Identity,
        oci: &Registry,
        key: &str,
        archives: &BTreeMap<StoreHash, ManagedArchive>,
        stats: &mut Stats,
    ) -> Self {
        // 两组请求独立推进，慢速 HEAD 不能阻塞逐路径验签。即使失败仍收齐两类诊断。
        let mut seen = HashSet::new();
        let blobs = stream::iter(archives.values().filter(|a| seen.insert(&a.nar_digest)))
            .map(|archive| async move { (&archive.nar_digest, archive.observe_blob(oci).await) })
            .buffer_unordered(VERIFY_CONCURRENCY)
            .collect::<BTreeMap<_, _>>();
        let manifests = stream::iter(archives)
            .map(|(hash, expected)| async move {
                Ok::<_, Infallible>((hash, expected.observe_manifest(oci, hash, key).await))
            })
            .buffer_unordered(VERIFY_CONCURRENCY);
        let progress = Progress::default();
        let (blobs, Ok(manifests)) = tokio::join!(
            blobs,
            progress.collect("逐路径核对受控清单", archives.len(), manifests)
        );
        stats.timing.blob_checks = blobs.len();
        stats.timing.manifest_checks = manifests.len();
        let observations = manifests
            .into_iter()
            .map(|(hash, manifest)| {
                let expected = archives[hash].clone();
                let head = blobs[&expected.nar_digest].clone();
                (
                    hash.clone(),
                    Observation {
                        expected,
                        head,
                        manifest,
                        downloads: Vec::new(),
                    },
                )
            })
            .collect();
        Self {
            identity,
            observations,
        }
    }

    pub(super) fn download_error(&mut self, digest: &NarDigest, error: &BuilderError) {
        self.blob_error(
            digest,
            DownloadFailure::Stream(Cause::error(download_status(error), error)),
        );
    }

    pub(super) fn blob_error(&mut self, digest: &NarDigest, failure: DownloadFailure) {
        for observation in self.observations.values_mut() {
            if observation.expected.nar_digest == *digest {
                observation.downloads.push(failure.clone());
            }
        }
    }

    fn evidence(&self) -> Option<Evidence> {
        let faults: BTreeMap<_, _> = self
            .observations
            .iter()
            .filter(|(_, observation)| observation.failed())
            .map(|(hash, observation)| (hash.clone(), Fault(observation.clone())))
            .collect();
        (!faults.is_empty()).then(|| Evidence {
            identity: self.identity.clone(),
            faults,
        })
    }

    pub(super) fn ensure_clean(&self, stats: &mut Stats) -> Result<(), Evidence> {
        let Some(evidence) = self.evidence() else {
            return Ok(());
        };
        let bodies: BTreeMap<_, _> = evidence
            .faults
            .values()
            .filter_map(|f| f.0.blob_status().map(|s| (&f.0.expected.nar_digest, s)))
            .collect();
        let count = |status| {
            bodies
                .values()
                .copied()
                .chain(
                    evidence
                        .faults
                        .values()
                        .filter_map(|f| f.0.manifest.status()),
                )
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
        Err(evidence)
    }
}

pub(super) fn download_status(error: &BuilderError) -> Status {
    use BuilderError::*;
    // 只有明确的归档内容证据可进入独立复核。普通 I/O 或业务失败不能触发隔离。
    match error {
        Oci(error) => classify(error),
        Archive(
            ArchiveError::ContentConflict
            | ArchiveError::Overflow
            | ArchiveError::SizeConflict
            | ArchiveError::Decode(_),
        ) => Conflict,
        Archive(
            ArchiveError::MissingSize
            | ArchiveError::SharedMetadata
            | ArchiveError::ClosureTooLarge
            | ArchiveError::MissingProbe
            | ArchiveError::SharedTooLarge
            | ArchiveError::Truncated
            | ArchiveError::DownloadOverflow,
        )
        | Io(_)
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
        | Json(_) => Transient,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error as IoError, ErrorKind};

    use nixcache_core::json::from_str;
    use reqwest::StatusCode;

    use super::*;

    fn inspection() -> Inspection {
        let entries: BTreeMap<StoreHash, IndexEntry> =
            from_str(include_str!("../round/selected.json")).unwrap();
        let (hash, entry) = entries.into_iter().next().unwrap();
        let expected = ManagedArchive::try_from(&entry).unwrap();
        let observation = Observation {
            head: Head::Measured {
                observed_size: expected.compressed_size.get(),
            },
            expected,
            manifest: Manifest::Present,
            downloads: Vec::new(),
        };
        Inspection {
            identity: Identity::try_new(
                "owner/cache".into(),
                7.try_into().unwrap(),
                1.try_into().unwrap(),
                "f".repeat(64),
                1.try_into().unwrap(),
                Level::Full,
            )
            .unwrap(),
            observations: BTreeMap::from([(hash, observation)]),
        }
    }

    #[test]
    fn failed_download_keeps_head_and_manifest_and_all_causes() {
        let mut check = inspection();
        let observation = check.observations.values_mut().next().unwrap();
        let digest = observation.expected.nar_digest.clone();
        observation.manifest = Manifest::Failed(Cause::missing());
        let manifest = observation.manifest.clone();
        let head = observation.head.clone();
        check.download_error(&digest, &ArchiveError::SizeConflict.into());
        let denied = OciError::BlobDownloadFailed(StatusCode::FORBIDDEN);
        check.blob_error(&digest, DownloadFailure::proxy(&denied));

        let evidence = check.evidence().unwrap();
        let encoded = to_string(&evidence).unwrap();
        let decoded: Evidence = from_str(&encoded).unwrap();
        let fault = decoded.faults().values().next().unwrap();
        assert!(decoded.repairable() && fault.check_body() && fault.check_manifest());
        assert_eq!(fault.0.head, head);
        assert_eq!(fault.0.manifest, manifest);
        assert!(matches!(fault.0.downloads.as_slice(), [
            DownloadFailure::Stream(Cause { status: Conflict, .. }),
            DownloadFailure::Proxy(Cause { status: Authentication, chain })
        ] if !chain.is_empty()));
    }

    #[test]
    fn rejects_spurious_or_inconsistent_evidence_and_unknown_fields() {
        let mut check = inspection();
        assert!(check.evidence().is_none());
        let observation = check.observations.values_mut().next().unwrap();
        let clean = to_string(observation).unwrap();
        assert!(from_str::<Fault>(&clean).is_err());
        observation.head = Head::Failed(Cause::missing());
        let valid = to_string(&check.evidence().unwrap()).unwrap();
        assert!(from_str::<Evidence>(&valid).unwrap().repairable());
        for text in [
            valid.replace(r#""compressed_size":2"#, r#""compressed_size":0"#),
            valid.replace(r#""expected":{"#, r#""expected":{"unknown":true,"#),
            valid.replace(r#""downloads":[]"#, r#""downloads":[],"unknown":null"#),
            valid.replace(
                r#""status":"missing""#,
                r#""status":"missing","observed_size":123"#,
            ),
            valid.replace("owner/cache", "a/b/c"),
            valid.replace(&"f".repeat(64), "invalid"),
            valid.replace(r#""frozen_at":1"#, r#""frozen_at":9223372036854775807"#),
        ] {
            assert_ne!(text, valid);
            assert!(from_str::<Evidence>(&text).is_err());
        }
        assert!(
            from_str::<Fault>(
                r#"{"compressed_size":0,"blob":"missing","observed_size":123,"manifest":"present"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn ordinary_failures_cannot_authorize_repair() {
        for error in [
            IoError::from(ErrorKind::Other).into(),
            ArchiveError::DownloadOverflow.into(),
            ArchiveError::Truncated.into(),
            OciError::BlobDownloadFailed(StatusCode::GATEWAY_TIMEOUT).into(),
            OciError::BlobDownloadFailed(StatusCode::UNAUTHORIZED).into(),
        ] {
            let mut check = inspection();
            let digest = check
                .observations
                .values()
                .next()
                .unwrap()
                .expected
                .nar_digest
                .clone();
            check.download_error(&digest, &error);
            assert!(!check.evidence().unwrap().repairable());
        }
        assert_eq!(
            download_status(&ArchiveError::ContentConflict.into()),
            Conflict
        );
    }
}
