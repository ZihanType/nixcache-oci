//! 只准备不可变候选。生产入口和账本由汇总各平台回执的独立作业提交。
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use error2::prelude::*;
use nixcache_core::{
    InputId, OriginMetadata, Repository, StorePath, SystemArch,
    metadata::{BuildIdentity, OfficialEvidence},
};
use nixcache_ghcr::roles::Upload;
use reqwest::{Client, StatusCode};
use tokio::sync::Semaphore;

use super::{super::live::Evidence, AppState, Inputs, LiveIndex, ProxyError, graph::Role};
use crate::{
    init::check_scheduling,
    nix::{
        ParallelExportConfig,
        diagnostic::{Cause, Decision, Failures, Stage},
        exporter::{ArchiveCache, ExportAttempts, ExportPhase, retryable},
        filter::NixPathInfoItem,
        official::{self, LookupError, lookup_error},
        signing::PathSigner,
    },
    options::SigningKeyArgs,
    receipt::{PrivateCandidate, content},
    registry::Access,
    server::{
        ServerCause,
        error::{build_error, proxy_error},
    },
};

// 与分段传输相同的 8 MiB 分界。按原始大小限制并发压缩和传输占用。
const LARGE_NAR: u64 = 8 << 20;

pub(super) enum ArchiveSize {
    Small,
    Large,
}

impl ArchiveSize {
    pub(super) fn of(item: &NixPathInfoItem) -> Self {
        if item.nar_size.get() >= LARGE_NAR {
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

#[must_use]
pub(super) enum Prepared {
    Private {
        candidate: Box<PrivateCandidate>,
        sent: bool,
    },
    Official {
        proof: OfficialEvidence,
        // 只标记收尾时实际补查成功的依赖，用于加密诊断。
        queried: bool,
    },
}

pub(super) enum Failure {
    Retry,
    Reject,
}

use ArchiveSize::{Large, Small};
use Failure::{Reject, Retry};

pub(super) struct Uploader {
    small: Semaphore,
    large: Semaphore,
    transfers: Mutex<HashMap<StorePath, ExportAttempts>>,
    archives: ArchiveCache,
    index: Arc<LiveIndex>,
    oci: Access<Upload>,
    official: OnceLock<Result<Client, LookupError>>,
    signer: PathSigner,
    pub(super) system: SystemArch,
    pub(super) repo: Repository,
    pub(super) input: InputId,
    pub(super) origin: OriginMetadata,
    pub(super) failures: Arc<Failures>,
}

impl Uploader {
    pub(super) async fn new(
        id: BuildIdentity,
        state: &AppState,
        oci: Access<Upload>,
        signing: &SigningKeyArgs,
        ctx: &Inputs,
        system: SystemArch,
        input: InputId,
    ) -> Result<Self, ProxyError> {
        let signing_key = signing
            .resolve_signing_key_file()
            .context(build_error::SigningKey2)
            .context(proxy_error::Build2)?;
        let key = ctx.public_key().context(proxy_error::Cli2)?;
        let index = state.index.live.clone();
        if key != &index.key || &id.repo != oci.repo() {
            return Err(build_error::ForeignTarget2
                .build()
                .context(proxy_error::Build2));
        }
        let (Some(name), Some(os), Some(arch)) = (
            ctx.runner_name.as_deref(),
            ctx.runner_os.as_deref(),
            ctx.runner_arch.as_deref(),
        ) else {
            return Err(build_error::MissingRunner2
                .build()
                .context(proxy_error::Build2));
        };
        if [name, os, arch].iter().any(|part| {
            part.trim().is_empty() || part.trim() != *part || part.contains(char::is_control)
        }) {
            return Err(build_error::MissingRunner2
                .build()
                .context(proxy_error::Build2));
        }
        let origin = OriginMetadata {
            run_id: id.run_id,
            run_attempt: id.run_attempt,
            runner_id: BuildIdentity::input_hash(format!("{os}\0{arch}\0{name}").as_bytes())
                .as_str()
                .try_into()
                .context(proxy_error::Input2)?,
            job_id: ctx
                .job
                .clone()
                .context(build_error::MissingIdentity2)
                .context(proxy_error::Build2)?,
        };
        check_scheduling(&oci)
            .await
            .context(proxy_error::Project2)?;
        let signer = PathSigner::load(&signing_key)
            .await
            .context(proxy_error::Project2)?;
        if signer.public_key() != &index.key {
            return Err(build_error::WrongKey2.build().context(proxy_error::Build2));
        }
        Ok(Self {
            repo: id.repo.clone(),
            input,
            small: Semaphore::new(Small.concurrency()),
            large: Semaphore::new(Large.concurrency()),
            transfers: Mutex::default(),
            failures: index
                .build_health
                .as_ref()
                .and_then(|health| health.failures.clone())
                .unwrap_or_default(),
            archives: ArchiveCache::default(),
            index,
            oci,
            official: OnceLock::new(),
            signer,
            system,
            origin,
        })
    }

    pub(super) async fn prepare(
        &self,
        item: &NixPathInfoItem,
        role: Role,
        phase: ExportPhase,
    ) -> Result<Prepared, Failure> {
        // 尚未进入导出器的裁定不消耗上传次数，以第 0 次标记。
        let refuse = |cause| {
            self.failures
                .record(phase, 0, Decision::Reject, cause, &item.path);
            Reject
        };
        let reject = |reason| refuse(Cause::evidence(reason));
        let expected = content(item);
        let hash = item.store_hash().clone();
        let evidence = self.index.evidence(&hash).map_err(|error| {
            let decision = if matches!(phase, ExportPhase::Background) {
                Decision::Defer
            } else {
                Decision::Failed
            };
            self.failures.record(
                phase,
                0,
                decision,
                Cause::evidence(error.variant()),
                &item.path,
            );
            Retry
        })?;
        if let Some(Evidence::Private(entry)) = evidence {
            if !LiveIndex::matches(&entry, &expected) {
                return Err(refuse(
                    Cause::evidence(ServerCause::PrivateConflict)
                        .sizes(entry.nar_size.get(), item.nar_size.get()),
                ));
            }
            return Ok(Prepared::Private {
                candidate: Box::new(PrivateCandidate {
                    manifest_digest: entry
                        .manifest
                        .as_ref()
                        .ok_or_else(|| reject(ServerCause::PrivateManifest))?
                        .digest
                        .clone(),
                    entry: entry.as_ref().clone(),
                    staged: false,
                }),
                sent: false,
            });
        }
        // 收尾才有经登记目标和本机真实引用核实的闭包。通知不能触发图外补查。
        let mut queried = false;
        let proof = if matches!(evidence, Some(Evidence::Isolated)) {
            // 有官方签名也不能把已知故障的私有归档当成免传项。
            if role != Role::Selected {
                return Err(reject(ServerCause::Isolated));
            }
            None
        } else if let Some(Evidence::Official(proof)) = evidence {
            Some(proof)
        } else if role == Role::Selected {
            match official::evidence(item, &self.index.key).await.attach() {
                Ok(evidence) => evidence,
                Err(error) => {
                    // 登记目标可由本机直接签署并上传，失败的免传查询仍交付给本次构建。
                    self.failures.record(
                        phase,
                        0,
                        Decision::Fallback,
                        Cause::official(&error),
                        &item.path,
                    );
                    None
                }
            }
        } else if let Some(proof) = official::local(item, &expected)
            .context(lookup_error::InvalidProof2)
            .map_err(|error| refuse(Cause::official(&error)))?
        {
            Some(proof)
        } else if role == Role::Sibling && official::claims_official(item) {
            return Err(refuse(Cause::official(&lookup_error::Signature2.build())));
        } else if matches!(phase, ExportPhase::Final) {
            if item.is_ignored() {
                return Err(reject(ServerCause::IgnoredDerivation));
            }
            let client = self
                .official
                .get_or_init(official::dependency_client)
                .as_ref()
                .map_err(|error| refuse(Cause::official(error)))?;
            match official::required(client, &hash).await.attach() {
                Ok(proof) => {
                    queried = true;
                    Some(proof)
                }
                // 同派生且有真实引用的其他输出仅在官方明确缺失时可转入私有上传。
                Err(LookupError::Http {
                    status: StatusCode::NOT_FOUND,
                    ..
                }) if role == Role::Sibling => None,
                Err(error) => return Err(refuse(Cause::official(&error))),
            }
        } else {
            return Err(reject(ServerCause::Unproven));
        };
        if let Some(proof) = proof {
            if proof.verify() != Some((hash, expected)) {
                return Err(refuse(
                    Cause::evidence(ServerCause::OfficialConflict)
                        .sizes(proof.nar_size.get(), item.nar_size.get()),
                ));
            }
            return Ok(Prepared::Official { proof, queried });
        }
        let slots = match ArchiveSize::of(item) {
            Large => &self.large,
            Small => &self.small,
        };
        let _slot = slots
            .acquire()
            .await
            .map_err(|_| refuse(Cause::new(Stage::Export, ServerCause::AcquireError)))?;
        let mut attempts = self
            .transfers
            .lock()
            .map_err(|_| refuse(Cause::new(Stage::Export, ServerCause::PoisonError)))?
            .remove(&item.path)
            .unwrap_or_else(|| {
                ExportAttempts::observed(self.failures.clone(), self.archives.clone())
            });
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
                    .map_err(|_| refuse(Cause::new(Stage::Export, ServerCause::PoisonError)))?
                    .insert(item.path.clone(), attempts);
                return Err(Retry);
            }
            Err(_) => return Err(Reject),
        };
        // 导出器已回读正文、两种摘要和路径清单。不能因复用相同 Blob 而遗漏新路径。
        if !LiveIndex::matches(exported.entry(), &expected) {
            return Err(refuse(Cause::new(
                Stage::PathManifest,
                ServerCause::ContentConflict,
            )));
        }
        Ok(Prepared::Private {
            candidate: Box::new(PrivateCandidate {
                manifest_digest: exported.manifest_digest().clone(),
                entry: exported.into_entry(),
                staged: true,
            }),
            sent: attempts.sent(),
        })
    }
}
