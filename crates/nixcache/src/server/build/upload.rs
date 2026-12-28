//! 只准备不可变候选。生产入口和账本由汇总各平台回执的独立作业提交。
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use nixcache_core::{
    OriginMetadata, SystemArch,
    metadata::{BuildIdentity, OfficialEvidence},
};
use nixcache_ghcr::{BlobTransfer, OciClient, OciError, ReqwestTransport};
use tokio::{
    sync::{Mutex as AsyncMutex, Semaphore},
    time::sleep,
};

use super::{super::live::Evidence, AppState, BuildSession, Env, LiveIndex, ProxyError};
use crate::{
    BuilderError,
    init::check_private_package,
    nix::{
        ParallelExportConfig, ParallelExporter, exporter::transient, filter::NixPathInfoItem,
        official, signing::PathSigner,
    },
    options::SigningKeyArgs,
    receipt::{PrivateCandidate, content, trust},
};

// 与分段传输相同的 8 MiB 分界。按原始大小限制并发压缩和传输占用。
pub(super) const LARGE_NAR: u64 = 8 * 1024 * 1024;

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

use Failure::{Reject, Retry};

fn classify(error: BuilderError) -> Failure {
    match error {
        BuilderError::Oci(oci) if transient(&oci) => Retry,
        // 校验下载时 StreamReader 以 io::Error 包装连接中断。
        BuilderError::Io(io)
            if io
                .get_ref()
                .and_then(|source| source.downcast_ref::<OciError>())
                .is_some_and(transient) =>
        {
            Retry
        }
        _ => Reject,
    }
}

pub(super) struct Uploader {
    small: Semaphore,
    large: Semaphore,
    transfers: Mutex<HashMap<String, BlobTransfer>>,
    // 同一份原始 NAR 的不同路径串行核对正文，后到者由 GHCR 按压缩摘要复用。
    archives: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    index: Arc<LiveIndex>,
    oci: OciClient<ReqwestTransport>,
    signer: PathSigner,
    system: SystemArch,
    pub(super) origin: OriginMetadata,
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
        check_private_package(&oci)
            .await
            .map_err(|_| BuildSession)?;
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
            small: Semaphore::new(ParallelExportConfig::default_concurrency()),
            large: Semaphore::new(1),
            transfers: Mutex::default(),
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
    ) -> Result<Prepared, Failure> {
        let expected = content(item).map_err(|_| Reject)?;
        let hash = item.store_hash().ok_or(Reject)?;
        let evidence = self.index.evidence(&hash).map_err(|_| Retry)?;
        if let Some(Evidence::Private(entry)) = evidence {
            if !LiveIndex::matches(&entry, &expected) {
                return Err(Reject);
            }
            return Ok(Prepared {
                candidate: Candidate::Private(Box::new(PrivateCandidate {
                    manifest_digest: entry.manifest.as_ref().ok_or(Reject)?.digest.clone(),
                    entry: entry.as_ref().clone(),
                    staged: false,
                })),
                sent: false,
            });
        }
        // 图外路径不能触发第三方探测、签名或上传。官方签名必须证明完全相同的原始内容。
        let proof = if let Some(Evidence::Official(proof)) = evidence {
            Some(proof)
        } else if authorized {
            official::evidence(item, &self.index.key).await
        } else {
            official::local(item, &expected)
        };
        if let Some(proof) = proof {
            if proof.verify() != Some((hash, expected)) {
                return Err(Reject);
            }
            return Ok(Prepared {
                candidate: Candidate::Official(proof),
                sent: false,
            });
        }
        if !authorized {
            return Err(Reject);
        }
        let slots = if item.nar_size >= LARGE_NAR {
            &self.large
        } else {
            &self.small
        };
        let _slot = slots.acquire().await.map_err(|_| Reject)?;
        let archive = self
            .archives
            .lock()
            .map_err(|_| Reject)?
            .entry(item.nar_hash.clone())
            .or_default()
            .clone();
        let _guard = archive.lock().await;
        let transfer = self
            .transfers
            .lock()
            .map_err(|_| Reject)?
            .entry(expected.clone())
            .or_default()
            .clone();
        // 仅对短暂网络故障、限流和服务错误退避重试，沿用导出器的两次重试上限。
        let mut backoff = [2, 4].into_iter();
        let exported = loop {
            let result = ParallelExporter::export_single_item_stream(
                item,
                &self.oci,
                self.system,
                Some(self.origin.clone()),
                transfer.clone(),
                &self.signer,
            )
            .await
            .map_err(classify);
            match result {
                Err(Retry) if let Some(seconds) = backoff.next() => {
                    sleep(Duration::from_secs(seconds)).await
                }
                other => break other?,
            }
        };
        // 导出器已回读正文、两种摘要和路径清单。不能因复用相同 Blob 而遗漏新路径。
        if !LiveIndex::matches(&exported.index_entry, &expected) {
            return Err(Reject);
        }
        self.transfers.lock().map_err(|_| Reject)?.remove(&expected);
        Ok(Prepared {
            candidate: Candidate::Private(Box::new(PrivateCandidate {
                entry: exported.index_entry,
                manifest_digest: exported.manifest_digest,
                staged: true,
            })),
            sent: transfer.sent(),
        })
    }
}
