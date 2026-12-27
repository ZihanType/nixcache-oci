//! 由构建代理核实归属后才可签名和发布。单路径协议测试只连接回环夹具。
use std::{collections::HashMap, path::Path, sync::Mutex};

use nixcache_core::{
    IndexEntry, NarDigest, OriginMetadata, StoreHash, SystemArch,
    metadata::{
        ArchiveProof, BuildIdentity, OfficialEvidence, PROOF_LIMIT, PublicationState, Published,
        Restore, verified_content,
    },
    validate_store_path,
};
use nixcache_ghcr::{BlobTransfer, OciClient, OciError, ReqwestTransport};
use serde::Serialize;
use serde_json::to_writer;
use thiserror::Error;
use tokio::sync::Semaphore;

mod restore;

use self::PublishError::{Archive, Configuration, Integrity, PrivatePackage};
use crate::{
    BuilderError,
    artifact::private_file,
    env::Env,
    init::check_private_package,
    metadata::{MetadataClient, MetadataError},
    nix::{
        ParallelExportConfig, ParallelExporter, exporter::transient, filter::NixPathInfoItem,
        official,
    },
    options::SigningKeyArgs,
    receipt::{content, trust, valid_retention, verify_private},
    snapshot::archives::verify_uploaded,
};

#[derive(Debug, Error)]
pub enum PublishError {
    #[error("请核实 CI 作业身份、包权限和签名配置")]
    Configuration,
    #[error("无法确认缓存包私有且拒绝匿名拉取")]
    PrivatePackage,
    #[error("产物归档上传或核对失败")]
    Archive,
    #[error("产物内容或签名校验失败")]
    Integrity,
    #[error(transparent)]
    Metadata(#[from] MetadataError),
}

fn archive_error(error: BuilderError) -> PublishError {
    match error {
        BuilderError::Oci(oci) if transient(&oci) => Archive,
        // 校验下载时 StreamReader 以 io::Error 包装连接中断。只重试可确认的网络错误。
        BuilderError::Io(io)
            if io
                .get_ref()
                .and_then(|source| source.downcast_ref::<OciError>())
                .is_some_and(transient) =>
        {
            Archive
        }
        _ => Integrity,
    }
}

/// 从服务响应核实的唯一状态。待发布可能已取得官方证据，但外部依赖还未就绪。
pub enum Publication {
    Published(Box<Published>),
    Official(OfficialEvidence),
    Pending(Option<OfficialEvidence>),
}

enum Preflight {
    Existing(Publication),
    Missing(ArchiveProof),
    New,
}

/// 后台任务可立即并发上传，只把核实完成的元数据留给小批提交。
pub(crate) enum PreparedPublication {
    Existing(Publication),
    Private {
        entry: Box<IndexEntry>,
        manifest: NarDigest,
        restore: Option<Restore>,
        uploaded: bool,
    },
    Official(OfficialEvidence),
}

impl PreparedPublication {
    pub(super) fn uploaded(&self) -> Option<Box<IndexEntry>> {
        match self {
            Self::Private {
                entry,
                uploaded: true,
                ..
            } => Some(entry.clone()),
            _ => None,
        }
    }
}

// 沿用分段读取的 8 MiB 分界。按原始 NAR 大小限制并发压缩与归档的内存峰值。
pub(crate) const LARGE_NAR: u64 = 8 * 1024 * 1024;

#[derive(Default, Serialize)]
pub(crate) struct ProofCounts {
    requested: usize,
    verified: usize,
    unavailable: usize,
    invalid: usize,
    conflicts: usize,
}

pub struct Publisher {
    small: Semaphore,
    large: Semaphore,
    transfers: Mutex<HashMap<String, BlobTransfer>>,
    restores: Mutex<HashMap<StoreHash, restore::Attempt>>,
    metadata: MetadataClient,
    oci: OciClient<ReqwestTransport>,
    key: String,
    signing_key: String,
    system: SystemArch,
}

// 单路径回环测试独立构造客户端，构建代理直接共享已建立的连接。
#[cfg(feature = "test-ghcr")]
use {
    crate::{nix::NixCli, options::OciTargetArgs},
    nixcache_ghcr::{RegistryCredentials, create_tokio_reqwest_client},
};

impl Publisher {
    pub(crate) fn origin(&self) -> Result<OriginMetadata, PublishError> {
        let id = self.metadata.identity();
        Ok(OriginMetadata {
            run_id: Some(id.run_id.parse().map_err(|_| Configuration)?),
            run_attempt: Some(id.run_attempt.parse().map_err(|_| Configuration)?),
            // 不同平台的托管 Runner 允许重名。只保留机器标识散列，缺名时不认定跨机。
            runner_id: Env::get("RUNNER_NAME").map(|name| {
                let os = Env::get("RUNNER_OS").unwrap_or_default();
                let arch = Env::get("RUNNER_ARCH").unwrap_or_default();
                BuildIdentity::input_hash(format!("{os}\0{arch}\0{name}").as_bytes())
            }),
            job_id: Env::get("GITHUB_JOB"),
        })
    }

    #[cfg(feature = "test-ghcr")]
    pub async fn from_actions(
        input: &Path,
        signing: &SigningKeyArgs,
    ) -> Result<Self, PublishError> {
        if Env::get_bool("GITHUB_ACTIONS") != Some(true) {
            return Err(Configuration);
        }
        let metadata = MetadataClient::from_actions(input)?;
        let credentials = RegistryCredentials::with_username(
            Env::get("GITHUB_ACTOR").ok_or(Configuration)?,
            Env::get("GITHUB_TOKEN").ok_or(Configuration)?,
        );
        let (repo, registry) = OciTargetArgs {
            repo: Some(metadata.identity().repo.clone()),
        }
        .resolve()
        .map_err(|_| Configuration)?;
        let oci =
            create_tokio_reqwest_client(&registry, &repo, credentials, true, Default::default())
                .map_err(|_| Configuration)?;
        Self::with_clients(metadata, oci, signing).await
    }

    pub(crate) async fn with_clients(
        metadata: MetadataClient,
        oci: OciClient<ReqwestTransport>,
        signing: &SigningKeyArgs,
    ) -> Result<Self, PublishError> {
        if Env::get_bool("GITHUB_ACTIONS") != Some(true) || oci.repo() != metadata.identity().repo {
            return Err(Configuration);
        }
        // 回执归属已登记的目标平台。交叉构建时不能以宿主平台覆盖它。
        let system = Env::get("NIXCACHE_SYSTEM")
            .as_deref()
            .map(SystemArch::parse_strict)
            .transpose()
            .map_err(|_| Configuration)?
            .unwrap_or_else(SystemArch::detect_current);
        let signing_key = signing.resolve_signing_key_str().ok_or(Configuration)?;
        let key = trust(Some(&signing_key)).await.map_err(|_| Configuration)?;
        if Env::get("NIXCACHE_PUBLIC_KEY").as_ref() != Some(&key) {
            return Err(Configuration);
        }
        check_private_package(&oci)
            .await
            .map_err(|_| PrivatePackage)?;
        Ok(Self {
            small: Semaphore::new(ParallelExportConfig::default_concurrency()),
            large: Semaphore::new(1),
            transfers: Mutex::default(),
            restores: Mutex::default(),
            metadata,
            oci,
            key,
            signing_key,
            system,
        })
    }

    #[cfg(feature = "test-ghcr")]
    async fn prepare_upload(
        &self,
        path: &str,
    ) -> Result<(String, PreparedPublication), PublishError> {
        validate_store_path(path).map_err(|_| Integrity)?;
        // 必须在签名和发送归档前通过受信工作流、轮次、缓存包和来源检查。
        let mut items = NixCli
            .get_path_infos_typed(&[path.to_owned()])
            .await
            .map_err(|_| Integrity)?;
        if items.len() != 1 || items[0].path != path {
            return Err(Integrity);
        }
        self.prepare_item(items.remove(0), true).await
    }

    pub(crate) fn begin_capture(&mut self) {
        self.metadata.begin_capture();
    }

    async fn existing(&self, hash: StoreHash, expected: &str) -> Result<Preflight, PublishError> {
        let state = self.metadata.prepare(hash, expected, &self.key).await?;
        if let Some(proof) = state.isolation {
            if state.published.is_some()
                || state.official.is_some()
                || proof.fingerprint != expected
            {
                return Err(Integrity);
            }
            let Some(archive) = proof.archive else {
                return Ok(Preflight::Existing(Publication::Pending(None)));
            };
            if verified_content(&archive.entry, &self.key)
                .ok_or(Integrity)?
                .1
                != expected
            {
                return Err(Integrity);
            }
            return Ok(Preflight::Missing(ArchiveProof {
                archive,
                version: proof.version.ok_or(Integrity)?,
            }));
        }
        let Some(state) = self.confirm(state, expected)? else {
            return Ok(Preflight::New);
        };
        Ok(Preflight::Existing(state))
    }

    /// 只取既有官方证明。未返回、签名失效或本地内容不一致都不能授权预检。
    pub(crate) async fn supplement_official(
        &self,
        items: &mut [NixPathInfoItem],
        candidates: HashMap<StoreHash, usize>,
    ) -> ProofCounts {
        let mut counts = ProofCounts {
            requested: candidates.len(),
            ..Default::default()
        };
        let mut hashes = candidates.keys().cloned().collect::<Vec<_>>();
        hashes.sort_unstable();
        for batch in hashes.chunks(PROOF_LIMIT) {
            let Ok(proofs) = self.metadata.proofs(batch).await else {
                counts.unavailable += batch.len();
                continue;
            };
            if proofs.len() > batch.len() {
                counts.invalid += batch.len();
                continue;
            }
            let mut verified = HashMap::new();
            for proof in proofs {
                let Some((hash, message)) = proof.verify() else {
                    counts.invalid += 1;
                    continue;
                };
                if batch.binary_search(&hash).is_err() {
                    counts.invalid += 1;
                    continue;
                }
                verified
                    .entry(hash)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some((message, proof.signature)));
            }
            for (hash, result) in verified {
                let Some((message, signature)) = result else {
                    counts.invalid += 1;
                    continue;
                };
                let item = &mut items[candidates[&hash]];
                if content(item).is_ok_and(|expected| expected == message) {
                    counts.verified += 1;
                    item.signatures.push(signature);
                } else {
                    counts.conflicts += 1;
                }
            }
        }
        counts
    }

    /// 图外运行引用即便暂时查不到官方证明，也没有退回私有签名和上传的入口。
    pub(crate) async fn prepare_official(
        &self,
        item: &NixPathInfoItem,
    ) -> Result<(String, PreparedPublication), PublishError> {
        let hash = item.store_hash().ok_or(Integrity)?;
        let expected = content(item).map_err(|_| Integrity)?;
        let evidence = official::local(item, &expected).ok_or(Integrity)?;
        let item = match self.existing(hash, &expected).await? {
            Preflight::Existing(state) => PreparedPublication::Existing(state),
            Preflight::New => PreparedPublication::Official(evidence),
            Preflight::Missing(..) => return Err(Integrity),
        };
        Ok((expected, item))
    }

    pub(crate) async fn prepare_item(
        &self,
        item: NixPathInfoItem,
        may_upload: bool,
    ) -> Result<(String, PreparedPublication), PublishError> {
        let hash = validate_store_path(&item.path).map_err(|_| Integrity)?;
        let mut items = [item];
        let expected = content(&items[0]).map_err(|_| Integrity)?;
        let existing = self.existing(hash, &expected).await?;
        // 只有同一份签名内容可以接续未核实的传输。甲发完正文却丢失响应时，乙可能已经
        // 发布同一路径。仍要按甲的签名和压缩身份重新导出核实，已存在的正文由 HEAD 复用。
        let sent = self
            .transfers
            .lock()
            .map_err(|_| Integrity)?
            .get(&expected)
            .is_some_and(BlobTransfer::sent);
        let missing = match existing {
            Preflight::Existing(state) if !sent || matches!(state, Publication::Official(_)) => {
                return Ok((expected, PreparedPublication::Existing(state)));
            }
            _ if !may_upload => return Err(Configuration),
            Preflight::Missing(proof) => Some(proof),
            Preflight::New
                if let Some(evidence) = official::evidence(&items[0], &self.key).await =>
            {
                return Ok((expected, PreparedPublication::Official(evidence)));
            }
            _ => None,
        };
        // 元数据合批不应扩大签名、压缩和发送正文的并发数。
        let slots = if items[0].nar_size >= LARGE_NAR {
            &self.large
        } else {
            &self.small
        };
        let _slot = slots.acquire().await.map_err(|_| Configuration)?;
        ParallelExporter::batch_sign_and_inject_signatures(&mut items, &self.signing_key)
            .await
            .map_err(|_| Integrity)?;
        let item = &items[0];
        verify_private(item, &self.key).map_err(|_| Integrity)?;
        let transfer = self
            .transfers
            .lock()
            .map_err(|_| Integrity)?
            .entry(expected.clone())
            .or_default()
            .clone();
        if let Some(proof) = &missing
            && let Some(prepared) = self.check_original(proof, &transfer).await?
        {
            self.transfers
                .lock()
                .map_err(|_| Integrity)?
                .remove(&expected);
            return Ok((expected, prepared));
        }
        let origin = self.origin()?;
        let exported = ParallelExporter::export_single_item_stream(
            item,
            &self.oci,
            self.system,
            Some(origin),
            transfer.clone(),
        )
        .await
        .map_err(archive_error)?;
        let entry = exported.index_entry;
        if verified_content(&entry, &self.key).ok_or(Integrity)?.1 != expected {
            return Err(Integrity);
        }
        // 导出时已回读受控清单。下面完整下载校验压缩和原始内容，无需额外 HEAD。
        let manifest = exported.manifest_digest;
        let restore = if let Some(ArchiveProof {
            archive: original,
            version,
        }) = missing
        {
            if original.entry.nar_digest == entry.nar_digest
                && (original.entry.narinfo_meta.file_size != entry.narinfo_meta.file_size
                    || original.manifest_digest != manifest)
            {
                return Err(Integrity);
            }
            Some(Restore {
                original: original.entry.nar_digest,
                version,
            })
        } else {
            None
        };
        verify_uploaded(&self.oci, &entry)
            .await
            .map_err(archive_error)?;
        // 此后由已核实的条目保留上传事实，提交丢包无须再次导出。
        self.transfers
            .lock()
            .map_err(|_| Integrity)?
            .remove(&expected);
        Ok((
            expected,
            PreparedPublication::Private {
                entry: Box::new(entry),
                manifest,
                restore,
                uploaded: transfer.sent(),
            },
        ))
    }

    #[cfg(feature = "test-ghcr")]
    pub async fn publish(&self, path: &str) -> Result<Publication, PublishError> {
        let (expected, prepared) = self.prepare_upload(path).await?;
        self.submit(expected, prepared).await
    }

    pub(crate) async fn submit(
        &self,
        expected: String,
        prepared: PreparedPublication,
    ) -> Result<Publication, PublishError> {
        let mut checked = None;
        let mut restoring = false;
        let state = match prepared {
            PreparedPublication::Existing(state) => return Ok(state),
            PreparedPublication::Official(evidence) => {
                self.metadata.official(evidence, expected.clone()).await?
            }
            PreparedPublication::Private {
                entry,
                manifest,
                restore,
                ..
            } => {
                checked = Some((
                    entry.nar_digest.clone(),
                    entry.narinfo_meta.file_size,
                    manifest.clone(),
                ));
                restoring = restore.is_some();
                self.metadata.publish(*entry, manifest, restore).await?
            }
        };
        let state = self.confirm(state, &expected)?.ok_or(Integrity)?;
        // Worker 可能选中另一台机器的压缩版本。只有正文身份、大小与清单都一致时
        // 才能沿用提交前的核实结果，否则核实胜出的归档。响应不符时留待补证。
        if let Publication::Published(stored) = &state {
            if let Some((_, size, manifest)) =
                checked.filter(|(digest, ..)| *digest == stored.entry.nar_digest)
            {
                // 同一正文已实际下载，返回的大小或清单不符时先向 Worker 补证。
                if size != stored.entry.narinfo_meta.file_size || manifest != stored.manifest_digest
                {
                    return Err(MetadataError::Unavailable.into());
                }
            } else {
                // 只读核对另一台机器选中的版本。已生效的清单缺失必须由独立修复流程处理。
                let size = stored.entry.narinfo_meta.file_size.ok_or(Integrity)?;
                if !self
                    .oci
                    .retention()
                    .present_nar(&stored.entry.nar_digest, size, &stored.manifest_digest)
                    .await
                    .map_err(|err| archive_error(err.into()))?
                {
                    return Err(MetadataError::Unavailable.into());
                }
                if restoring {
                    verify_uploaded(&self.oci, &stored.entry)
                        .await
                        .map_err(archive_error)?;
                }
            }
            if restoring {
                self.record_restore(stored)?;
            }
        }
        Ok(state)
    }

    // 未命中仅供预检决定是否上传，提交完成后不能接受空状态。
    fn confirm(
        &self,
        state: PublicationState,
        expected: &str,
    ) -> Result<Option<Publication>, PublishError> {
        let (proof, outcome) = match (state.published, state.official, state.pending) {
            (None, None, false) => return Ok(None),
            (None, None, true) => return Ok(Some(Publication::Pending(None))),
            (Some(stored), None, false) => (
                verified_content(&stored.entry, &self.key),
                Publication::Published(Box::new(stored)),
            ),
            (None, Some(official), pending) => (
                official.verify(),
                if pending {
                    Publication::Pending(Some(official))
                } else {
                    Publication::Official(official)
                },
            ),
            _ => return Err(Integrity),
        };
        if proof.ok_or(Integrity)?.1 != expected {
            return Err(MetadataError::Conflict.into());
        }
        // 预检与新发布使用相同的回执依据。缺少有效的保留期限或独立清单摘要时，
        // 由收尾向 Worker 补证，不能借生产索引或 GHCR 猜测本轮裁定。
        if let Publication::Published(stored) = &outcome
            && (!valid_retention(stored) || stored.manifest_digest == stored.entry.nar_digest)
        {
            return Err(MetadataError::Unavailable.into());
        }
        Ok(Some(outcome))
    }
}

fn save_private(path: &Path, data: &impl Serialize) -> Result<(), PublishError> {
    let file = private_file(path).map_err(|_| Configuration)?;
    to_writer(file, data).map_err(|_| Configuration)
}

#[cfg(feature = "test-ghcr")]
pub fn save_evidence(path: &Path, evidence: &OfficialEvidence) -> Result<(), PublishError> {
    save_private(path, evidence)
}

/// 即使发生冲突的 Runner 已退出，收尾任务仍能判定本轮失败。诊断文件只允许本人读取。
pub async fn check_round(input: &Path, diagnostics: Option<&Path>) -> Result<(), PublishError> {
    if save_conflicts(&MetadataClient::from_actions(input)?, diagnostics).await? {
        return Err(MetadataError::Conflict.into());
    }
    Ok(())
}

pub(crate) async fn save_conflicts(
    client: &MetadataClient,
    diagnostics: Option<&Path>,
) -> Result<bool, PublishError> {
    let conflicts = client.conflicts().await?;
    if !conflicts.is_empty()
        && let Some(path) = diagnostics
    {
        save_private(path, &conflicts)?;
    }
    Ok(!conflicts.is_empty())
}
