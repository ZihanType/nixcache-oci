//! 只准备不可变候选。生产入口和账本由汇总各平台回执的独立作业提交。
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use nixcache_core::{
    OriginMetadata, SystemArch,
    metadata::{BuildIdentity, OfficialEvidence},
};
use nixcache_ghcr::{OciClient, ReqwestTransport};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use super::{
    super::{ProxyIndexError, live::Evidence},
    AppState, BuildSession, Env, LiveIndex, ProxyError,
};
use crate::{
    init::check_scheduling,
    nix::{
        ParallelExportConfig,
        diagnostic::{Cause, Failures},
        exporter::{ExportAttempts, ExportPhase, retryable},
        filter::NixPathInfoItem,
        official,
        signing::PathSigner,
    },
    options::SigningKeyArgs,
    receipt::{PrivateCandidate, content, trust},
};

// 与分段传输相同的 8 MiB 分界。按原始大小限制并发压缩和传输占用。
const LARGE_NAR: u64 = 8 * 1024 * 1024;

pub(super) enum ArchiveSize {
    Small,
    Large,
}

impl ArchiveSize {
    pub(super) fn of(item: &NixPathInfoItem) -> Self {
        if item.nar_size >= LARGE_NAR {
            Self::Large
        } else {
            Self::Small
        }
    }

    pub(super) fn concurrency(self) -> usize {
        match self {
            Self::Small => ParallelExportConfig::default_concurrency(),
            // 每台构建机保留独立的一路大归档传输，限制并行压缩和内存占用。
            Self::Large => 1,
        }
    }
}

pub(super) enum Candidate {
    Private(Box<PrivateCandidate>),
    Official(OfficialEvidence),
}

pub(super) struct Prepared {
    pub(super) candidate: Candidate,
    pub(super) sent: bool,
}

pub(super) enum Failure {
    Retry,
    Reject,
}

use ArchiveSize::{Large, Small};
use Failure::{Reject, Retry};

pub(super) fn index_cause(stage: &'static str, error: ProxyIndexError) -> Cause {
    let variant = match error {
        ProxyIndexError::Isolated => "ProxyIndexError::Isolated",
        ProxyIndexError::Integrity => "ProxyIndexError::Integrity",
        ProxyIndexError::Archive => "ProxyIndexError::Archive",
        ProxyIndexError::Unavailable => "ProxyIndexError::Unavailable",
    };
    Cause::new(stage, variant)
}

pub(super) struct Uploader {
    small: Semaphore,
    large: Semaphore,
    transfers: Mutex<HashMap<String, ExportAttempts>>,
    // 同一份原始 NAR 的不同路径串行核对正文，后到者由 GHCR 按压缩摘要复用。
    archives: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    index: Arc<LiveIndex>,
    oci: OciClient<ReqwestTransport>,
    signer: PathSigner,
    system: SystemArch,
    pub(super) origin: OriginMetadata,
    pub(super) failures: Arc<Failures>,
}

impl Uploader {
    pub(super) async fn new(
        id: BuildIdentity,
        state: &AppState,
        signing: &SigningKeyArgs,
    ) -> Result<Self, ProxyError> {
        let system = SystemArch::parse_strict(&Env::get("NIXCACHE_SYSTEM").ok_or(BuildSession)?)
            .map_err(|_| BuildSession)?;
        let signing_key = signing.resolve_signing_key_str().ok_or(BuildSession)?;
        let key = trust(Some(&signing_key)).await.map_err(|_| BuildSession)?;
        let index = state.index.live.clone();
        let oci = state.oci_client.clone();
        if key != index.key || oci.repo() != id.repo {
            return Err(BuildSession);
        }
        check_scheduling(&oci).await.map_err(|_| BuildSession)?;
        let signer = PathSigner::load(&signing_key)
            .await
            .map_err(|_| BuildSession)?;
        if signer.public_key != index.key {
            return Err(BuildSession);
        }
        let origin = OriginMetadata {
            run_id: Some(id.run_id.parse().map_err(|_| BuildSession)?),
            run_attempt: Some(id.run_attempt.parse().map_err(|_| BuildSession)?),
            runner_id: Env::get("RUNNER_NAME").map(|name| {
                let os = Env::get("RUNNER_OS").unwrap_or_default();
                let arch = Env::get("RUNNER_ARCH").unwrap_or_default();
                BuildIdentity::input_hash(format!("{os}\0{arch}\0{name}").as_bytes())
            }),
            job_id: Env::get("GITHUB_JOB"),
        };
        Ok(Self {
            small: Semaphore::new(Small.concurrency()),
            large: Semaphore::new(Large.concurrency()),
            transfers: Mutex::default(),
            failures: Arc::default(),
            archives: Mutex::default(),
            index,
            oci,
            signer,
            system,
            origin,
        })
    }

    pub(super) async fn prepare(
        &self,
        item: &NixPathInfoItem,
        authorized: bool,
        phase: ExportPhase,
    ) -> Result<Prepared, Failure> {
        // 尚未进入导出器的裁定不消耗上传次数，以第 0 次标记。
        let refuse = |cause| {
            self.failures.record(phase, 0, "reject", cause, &item.path);
            Reject
        };
        let reject = |reason| refuse(Cause::new("evidence", reason));
        let expected = content(item).map_err(|error| refuse(Cause::project("evidence", &error)))?;
        let hash = item.store_hash().ok_or_else(|| reject("path"))?;
        let evidence = self.index.evidence(&hash).map_err(|error| {
            let decision = if matches!(phase, ExportPhase::Background) {
                "defer"
            } else {
                "failed"
            };
            self.failures.record(
                phase,
                0,
                decision,
                index_cause("evidence", error),
                &item.path,
            );
            Retry
        })?;
        if let Some(Evidence::Private(entry)) = evidence {
            if !LiveIndex::matches(&entry, &expected) {
                return Err(refuse(
                    Cause::new("evidence", "privateConflict").sizes(entry.nar_size, item.nar_size),
                ));
            }
            return Ok(Prepared {
                candidate: Candidate::Private(Box::new(PrivateCandidate {
                    manifest_digest: entry
                        .manifest
                        .as_ref()
                        .ok_or_else(|| reject("privateManifest"))?
                        .digest
                        .clone(),
                    entry: entry.as_ref().clone(),
                    staged: false,
                })),
                sent: false,
            });
        }
        // 图外路径不能触发第三方探测、签名或上传。官方签名必须证明完全相同的原始内容。
        let proof = if matches!(evidence, Some(Evidence::Isolated)) {
            // 有官方签名也不能把已知故障的私有归档当成免传项。
            None
        } else if let Some(Evidence::Official(proof)) = evidence {
            Some(proof)
        } else if authorized {
            official::evidence(item, &self.index.key).await
        } else {
            official::local(item, &expected)
        };
        if let Some(proof) = proof {
            if proof.verify() != Some((hash, expected)) {
                return Err(refuse(
                    Cause::new("evidence", "officialConflict").sizes(proof.nar_size, item.nar_size),
                ));
            }
            return Ok(Prepared {
                candidate: Candidate::Official(proof),
                sent: false,
            });
        }
        if !authorized {
            return Err(reject("unproven"));
        }
        let slots = match ArchiveSize::of(item) {
            Large => &self.large,
            Small => &self.small,
        };
        let _slot = slots
            .acquire()
            .await
            .map_err(|_| refuse(Cause::new("export", "AcquireError")))?;
        let archive = self
            .archives
            .lock()
            .map_err(|_| refuse(Cause::new("export", "PoisonError")))?
            .entry(item.nar_hash.clone())
            .or_default()
            .clone();
        let _guard = archive.lock().await;
        let mut attempts = self
            .transfers
            .lock()
            .map_err(|_| refuse(Cause::new("export", "PoisonError")))?
            .remove(&item.path)
            .unwrap_or_else(|| ExportAttempts::observed(self.failures.clone()));
        let exported = match attempts
            .export(
                phase,
                item,
                &self.oci,
                self.system,
                Some(self.origin.clone()),
                &self.signer,
            )
            .await
        {
            Ok(exported) => exported,
            Err(error) if retryable(&error) => {
                self.transfers
                    .lock()
                    .map_err(|_| refuse(Cause::new("export", "PoisonError")))?
                    .insert(item.path.clone(), attempts);
                return Err(Retry);
            }
            Err(_) => return Err(Reject),
        };
        // 导出器已回读正文、两种摘要和路径清单。不能因复用相同 Blob 而遗漏新路径。
        if !LiveIndex::matches(&exported.index_entry, &expected) {
            return Err(refuse(Cause::new("pathManifest", "contentConflict")));
        }
        Ok(Prepared {
            candidate: Candidate::Private(Box::new(PrivateCandidate {
                entry: exported.index_entry,
                manifest_digest: exported.manifest_digest,
                staged: true,
            })),
            sent: attempts.sent(),
        })
    }
}
