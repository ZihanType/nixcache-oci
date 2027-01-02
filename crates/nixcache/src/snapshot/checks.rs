//! 同一正文的 HEAD 和受控清单的 GET 互不替代。只有明确的缺失能作为后续复核依据。
use error2::prelude::*;
use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
    num::NonZeroU64,
};

use super::{Faults, Level, Stats, WorkflowError};
use futures_util::{StreamExt, stream};
use nixcache_core::{
    BuildRound, ExpiresAt, FrozenAt, NarDigest, PublicKey, Repository, RunId, SnapshotId,
    StoreHash, cli_result, metadata::SignedEntry,
};
use nixcache_ghcr::{
    CompressionError as ZstdError, ContentDigest, OciClient, OciError, ReqwestTransport,
    TokenError, TransportError, client::VerifiedManifest,
};
use serde::{Deserialize, Serialize};
use serde_json::to_string;

use self::Status::*;
use crate::{
    BuilderError,
    progress::Progress,
    round::VERIFY_CONCURRENCY,
    validation::ArchiveError,
    workflow::{Causes, workflow_error},
};

#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManagedArchive {
    compressed_size: NonZeroU64,
    manifest_digest: NarDigest,
    nar_digest: NarDigest,
}

impl From<VerifiedManifest<'_>> for ManagedArchive {
    fn from(verified: VerifiedManifest<'_>) -> Self {
        Self {
            compressed_size: verified.size(),
            manifest_digest: verified.digest().clone(),
            nar_digest: verified.entry().nar_digest.clone(),
        }
    }
}

impl TryFrom<SignedEntry<'_>> for ManagedArchive {
    type Error = WorkflowError;

    fn try_from(checked: SignedEntry<'_>) -> Result<Self, Self::Error> {
        let entry = checked.entry();
        Ok(Self {
            compressed_size: checked.size(),
            manifest_digest: entry
                .manifest
                .as_ref()
                .context(workflow_error::MissingPathManifest2)?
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
        PackageRequest {
            source: failure, ..
        } => http_status(failure.status().as_u16()),
        BlobCheckFailed { status, .. }
        | BlobDownloadFailed { status, .. }
        | ManifestPushFailed { status, .. }
        | ManifestFetchFailed { status, .. }
        | Token {
            source: TokenError::ExchangeFailed { status, .. },
            ..
        }
        | Transport {
            source:
                TransportError::HttpStatus { status, .. } | TransportError::RequestStatus { status, .. },
            ..
        } => http_status(status.as_u16()),
        Token {
            source: TokenError::FlightTimeout { .. },
            ..
        } => Timeout,
        Token {
            source: TokenError::FlightConnection { .. } | TokenError::FlightIo { .. },
            ..
        } => Transient,
        AuthenticationFailed { .. } | AuthChallengeInvalid { .. } | Token { .. } => Authentication,
        Transport {
            source: TransportError::Timeout { .. },
            ..
        } => Timeout,
        InvalidDescriptor { .. }
        | DigestMismatch { .. }
        | HeaderDigestMismatch { .. }
        | InvalidDigestHeader { .. }
        | Transport {
            source: TransportError::LengthOverflow { .. },
            ..
        }
        | Transport {
            source: TransportError::ContentLength { .. },
            ..
        }
        | SizeMismatch { .. }
        | SizeLimitExceeded { .. }
        | InvalidUtf8Manifest { .. }
        | Compression {
            source:
                ZstdError::Decode { .. }
                | ZstdError::EmptyBuffer { .. }
                | ZstdError::InvalidMagic { .. }
                | ZstdError::OutputLimitExceeded { .. },
            ..
        }
        | Json { .. }
        | Core { .. } => Conflict,
        InvalidEndpoint { .. }
        | DeletionVerificationFailed { .. }
        | PaginationFailed { .. }
        | InvalidRegistry { .. }
        | InvalidRepository { .. }
        | PackageUnverified { .. }
        | BlobUploadFailed { .. }
        | IndexNotVisible { .. }
        | UploadDigestUnavailable { .. }
        | UploadLocation { .. }
        | UnsupportedMediaType { .. }
        | Compression {
            source: ZstdError::Encode { .. },
            ..
        }
        | Io { .. }
        | Transport { .. } => Transient,
        AuthenticationNotReplayable { .. } => Authentication,
    }
}

/// HEAD 实际长度、清单观测和后续传输故障各自保留，缺失不携带伪造的实际长度。
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[must_use]
pub(super) enum Head {
    Measured { observed_size: u64 },
    Missing,
    Failed(Cause),
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[must_use]
pub(super) enum Manifest {
    Present,
    Missing,
    Failed(Cause),
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cause {
    status: Status,
    chain: Causes,
}

impl Cause {
    fn error(status: Status, error: &(impl Error2 + 'static)) -> Self {
        Self {
            status,
            chain: Causes::capture(error),
        }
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

// 不比较说明文字和源码位置。同一正文的实测值、请求阶段、失败顺序与业务结论必须一致。
impl Observation {
    fn agrees_on_body(&self, other: &Self) -> bool {
        let head = match (&self.head, &other.head) {
            (Head::Failed(left), Head::Failed(right)) => left.status == right.status,
            (Head::Measured { observed_size: a }, Head::Measured { observed_size: b }) => a == b,
            (Head::Missing, Head::Missing) => true,
            (Head::Measured { .. } | Head::Missing | Head::Failed(_), _) => false,
        };
        head && self.expected.compressed_size == other.expected.compressed_size
            && self.downloads.len() == other.downloads.len()
            && self
                .downloads
                .iter()
                .zip(&other.downloads)
                .all(|(a, b)| match (a, b) {
                    (DownloadFailure::Stream(a), DownloadFailure::Stream(b))
                    | (DownloadFailure::Proxy(a), DownloadFailure::Proxy(b)) => {
                        a.status == b.status
                    }
                    (DownloadFailure::Proxy(_), DownloadFailure::Stream(_))
                    | (DownloadFailure::Stream(_), DownloadFailure::Proxy(_)) => false,
                })
    }
}

impl Observation {
    /// `None` 表示该正文未观察到异常，无需为其计入故障统计。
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
            return workflow_error::DiagnosticScope2.fail();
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
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    repo: Repository,
    run: RunId,
    round: BuildRound,
    snapshot_digest: SnapshotId,
    frozen_at: FrozenAt,
    expires_at: ExpiresAt,
    level: Level,
}

impl Identity {
    pub(super) fn new(
        repo: Repository,
        run: RunId,
        round: BuildRound,
        snapshot_digest: SnapshotId,
        frozen_at: FrozenAt,
        expires_at: ExpiresAt,
        level: Level,
    ) -> Self {
        Self {
            repo,
            run,
            round,
            snapshot_digest,
            frozen_at,
            expires_at,
            level,
        }
    }

    pub(super) fn run(&self) -> RunId {
        self.run
    }
    pub(super) fn round(&self) -> BuildRound {
        self.round
    }
    pub(super) fn digest(&self) -> &SnapshotId {
        &self.snapshot_digest
    }
    pub(super) fn expires_at(&self) -> ExpiresAt {
        self.expires_at
    }
    pub(super) fn frozen_at(&self) -> FrozenAt {
        self.frozen_at
    }
}

/// 仅写入加密附件。修复需要独立核对目标和快照，并重新检查 GHCR 当前实物。
#[must_use]
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(try_from = "EvidenceWire")]
pub struct Evidence {
    identity: Identity,
    faults: BTreeMap<StoreHash, Fault>,
}
impl std::fmt::Display for Evidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { faults, .. } = self;
        write!(f, "原快照归档核对失败 {faults:?}")
    }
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
            return workflow_error::DiagnosticScope2.fail();
        }
        let mut shared = BTreeMap::new();
        for fault in wire.faults.values() {
            let obs = &fault.0;
            if shared
                .insert(&obs.expected.nar_digest, obs)
                .is_some_and(|prior| !obs.agrees_on_body(prior))
            {
                return workflow_error::DiagnosticScope2.fail();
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
    /// `None` 表示远端长度与预期一致，没有需要分类的正文异常。
    pub(super) fn head_status(&self, head: &Head) -> Option<Status> {
        match head {
            Head::Measured { observed_size } => {
                (*observed_size != self.compressed_size.get()).then_some(Conflict)
            }
            Head::Missing => Some(Missing),
            Head::Failed(cause) => Some(cause.status),
        }
    }

    pub(super) async fn observe_blob(&self, oci: &Registry) -> Head {
        match oci
            .blobs()
            .head_size(&ContentDigest::from(&self.nar_digest))
            .await
            .attach()
        {
            Ok(Some(observed_size)) => Head::Measured { observed_size },
            Ok(None) => Head::Missing,
            Err(error) => Head::Failed(Cause::oci(&error)),
        }
    }

    pub(super) async fn observe_manifest(
        &self,
        oci: &Registry,
        hash: &StoreHash,
        key: &PublicKey,
    ) -> Manifest {
        match oci
            .paths()
            .present(hash, &self.nar_digest, &self.manifest_digest, key)
            .await
            .attach()
        {
            Ok(true) => Manifest::Present,
            Ok(false) => Manifest::Missing,
            Err(error) => Manifest::Failed(Cause::oci(&error)),
        }
    }
}

impl Manifest {
    /// `None` 表示已读到匹配的原始清单，没有清单故障。
    pub(super) fn status(&self) -> Option<Status> {
        match self {
            Self::Present => None,
            Self::Missing => Some(Missing),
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
        key: &PublicKey,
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

    /// `None` 表示全部观测均通过，没有可提交给修复操作的故障证据。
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
        cli_result!("{}", to_string(stats).expect("统计只含标量和平台编号"));
        Err(evidence)
    }
}

pub(super) fn download_status(error: &BuilderError) -> Status {
    use BuilderError::*;
    // 只有明确的归档内容证据可进入独立复核。普通 I/O 或业务失败不能触发隔离。
    match error {
        Oci { source: error, .. } => classify(error),
        Archive {
            source:
                ArchiveError::ContentConflict { .. }
                | ArchiveError::NarMismatch { .. }
                | ArchiveError::Oversized { .. }
                | ArchiveError::Overflow { .. }
                | ArchiveError::SizeConflict { .. }
                | ArchiveError::Decode { .. },
            ..
        } => Conflict,
        Archive {
            source:
                ArchiveError::MissingSize { .. }
                | ArchiveError::SharedMetadata { .. }
                | ArchiveError::ClosureTooLarge { .. }
                | ArchiveError::MissingProbe { .. }
                | ArchiveError::SharedTooLarge { .. }
                | ArchiveError::Truncated { .. }
                | ArchiveError::DownloadOverflow { .. },
            ..
        }
        | Io { .. }
        | Receipt { .. }
        | Production { .. }
        | Retention { .. }
        | Initialization { .. }
        | Rebuild { .. }
        | Verification { .. }
        | Export { .. }
        | Artifact { .. }
        | Inventory { .. }
        | Report { .. }
        | Metrics { .. }
        | Flake { .. }
        | Credentials { .. }
        | Nix { .. }
        | Compression { .. }
        | Signing { .. }
        | Core { .. }
        | Cli { .. }
        | InitPackagePublic { .. }
        | InitPackageInternal { .. }
        | InitVisibilityUnavailable { .. }
        | Join { .. }
        | Json { .. } => Transient,
    }
}

impl std::error::Error for Evidence {}

#[cfg(test)]
mod tests {
    use std::io::{Error as IoError, ErrorKind};

    use nixcache_core::{IndexEntry, SystemArch, json::from_str};
    use nixcache_ghcr::error::oci_error;
    use reqwest::StatusCode;

    use super::*;
    use crate::{
        error::builder_error,
        receipt::{Submission, check_entry},
        validation::archive_error,
    };

    impl ManagedArchive {
        pub(in crate::snapshot) fn fixture(entry: &IndexEntry) -> Self {
            let sub: Submission = from_str(include_str!("../round/receipt.json")).unwrap();
            let signed = check_entry(
                entry,
                &entry.fingerprint(),
                sub.receipt.public_key.as_ref().unwrap(),
                SystemArch::X86_64Linux,
            )
            .unwrap();
            Self::try_from(signed).unwrap()
        }
    }

    fn inspection() -> Inspection {
        let entries: BTreeMap<StoreHash, IndexEntry> =
            from_str(include_str!("../round/selected.json")).unwrap();
        let (hash, entry) = entries.into_iter().next().unwrap();
        let expected = ManagedArchive::fixture(&entry);
        let observation = Observation {
            head: Head::Measured {
                observed_size: expected.compressed_size.get(),
            },
            expected,
            manifest: Manifest::Present,
            downloads: Vec::new(),
        };
        Inspection {
            identity: Identity::new(
                "owner/cache".parse().unwrap(),
                7.try_into().unwrap(),
                1.try_into().unwrap(),
                "f".repeat(64).parse().unwrap(),
                1.try_into().unwrap(),
                17.try_into().unwrap(),
                Level::Full,
            ),
            observations: BTreeMap::from([(hash, observation)]),
        }
    }

    #[test]
    fn failed_download_keeps_head_and_manifest_and_all_causes() {
        let mut check = inspection();
        let observation = check.observations.values_mut().next().unwrap();
        let digest = observation.expected.nar_digest.clone();
        observation.manifest = Manifest::Missing;
        let manifest = observation.manifest.clone();
        let head = observation.head.clone();
        check.download_error(
            &digest,
            &archive_error::SizeConflict2 {
                expected: 2u64,
                actual: 1u64,
            }
            .build()
            .context(builder_error::Archive2),
        );
        let denied = oci_error::BlobDownloadFailed2 {
            status: StatusCode::FORBIDDEN,
        }
        .build();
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
        ] if !chain.to_string().is_empty()));
    }

    #[test]
    fn rejects_spurious_or_inconsistent_evidence_and_unknown_fields() {
        let mut check = inspection();
        assert!(check.evidence().is_none());
        let observation = check.observations.values_mut().next().unwrap();
        let clean = to_string(observation).unwrap();
        assert!(from_str::<Fault>(&clean).is_err());
        observation.head = Head::Missing;
        let valid = to_string(&check.evidence().unwrap()).unwrap();
        assert!(from_str::<Evidence>(&valid).unwrap().repairable());
        for text in [
            valid.replace(r#""compressed_size":2"#, r#""compressed_size":0"#),
            valid.replace(r#""expected":{"#, r#""expected":{"unknown":true,"#),
            valid.replace(r#""downloads":[]"#, r#""downloads":[],"unknown":null"#),
            valid.replace(
                r#""head":"missing""#,
                r#""head":{"failed":{"status":"timeout","chain":[]}}"#,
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
    fn body_evidence_excludes_trace_text_but_preserves_phase_and_measurement() {
        let mut left = inspection().observations.into_values().next().unwrap();
        let first = archive_error::Truncated2.build();
        let second = archive_error::Truncated2.build();
        let a = Cause::error(Conflict, &first);
        let b = Cause::error(Conflict, &second);
        assert_ne!(a.chain, b.chain);
        left.head = Head::Failed(a.clone());
        left.downloads.push(DownloadFailure::Stream(a));
        let mut right = left.clone();
        right.head = Head::Failed(b.clone());
        right.downloads = vec![DownloadFailure::Stream(b.clone())];
        assert!(left.agrees_on_body(&right));
        right.downloads = vec![DownloadFailure::Proxy(b)];
        assert!(!left.agrees_on_body(&right));
        right.downloads.clone_from(&left.downloads);
        left.head = Head::Measured { observed_size: 2 };
        right.head = Head::Measured { observed_size: 3 };
        assert!(!left.agrees_on_body(&right));
    }

    #[test]
    fn ordinary_failures_cannot_authorize_repair() {
        for error in [
            IoError::from(ErrorKind::Other).context(builder_error::Io2),
            archive_error::DownloadOverflow2
                .build()
                .context(builder_error::Archive2),
            archive_error::Truncated2
                .build()
                .context(builder_error::Archive2),
            oci_error::BlobDownloadFailed2 {
                status: StatusCode::GATEWAY_TIMEOUT,
            }
            .build()
            .context(builder_error::Oci2),
            oci_error::BlobDownloadFailed2 {
                status: StatusCode::UNAUTHORIZED,
            }
            .build()
            .context(builder_error::Oci2),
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
            download_status(
                &archive_error::ContentConflict2
                    .build()
                    .context(builder_error::Archive2)
            ),
            Conflict
        );
    }
}
