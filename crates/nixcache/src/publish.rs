//! 受信 CI 的单产物发布入口。只接受作业已核实的显式路径，不接收代理请求。
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use std::{fs::OpenOptions, path::Path};

use nixcache_core::{
    IndexEntry, NarDigest, OriginMetadata, SystemArch,
    metadata::{Published, verified_content},
    validate_store_path,
};
use nixcache_ghcr::{
    OciClient, RegistryCredentials, ReqwestTransport, create_tokio_reqwest_client,
};
use serde_json::to_writer;
use thiserror::Error;

use self::PublishError::{Archive, Configuration, Integrity, PrivatePackage};
use crate::{
    env::Env,
    init::check_private_package,
    metadata::{MetadataClient, MetadataError},
    nix::{NixCli, ParallelExporter},
    options::{OciTargetArgs, SigningKeyArgs},
    publication::archives::verify_uploaded,
    receipt::{content, trust, verify_private},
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

pub struct Publisher {
    metadata: MetadataClient,
    oci: OciClient<ReqwestTransport>,
    key: String,
    signing_key: String,
}

impl Publisher {
    pub async fn from_actions(
        input: &Path,
        signing: &SigningKeyArgs,
    ) -> Result<Self, PublishError> {
        if Env::get_bool("GITHUB_ACTIONS") != Some(true) {
            return Err(Configuration);
        }
        let metadata = MetadataClient::from_actions(input)?;
        let signing_key = signing.resolve_signing_key_str().ok_or(Configuration)?;
        let key = trust(Some(&signing_key)).await.map_err(|_| Configuration)?;
        if Env::get("NIXCACHE_PUBLIC_KEY").as_ref() != Some(&key) {
            return Err(Configuration);
        }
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
        check_private_package(&oci)
            .await
            .map_err(|_| PrivatePackage)?;
        Ok(Self {
            metadata,
            oci,
            key,
            signing_key,
        })
    }

    async fn verify_archive(&self, entry: &IndexEntry) -> Result<NarDigest, PublishError> {
        let size = entry.narinfo_meta.file_size.ok_or(Integrity)?;
        let archive = self
            .oci
            .retention()
            .ensure_nar(&entry.nar_digest, size, true)
            .await
            .map_err(|_| Archive)?;
        NarDigest::parse(&archive.manifest_digest).map_err(|_| Integrity)
    }

    pub async fn publish(&self, path: &str) -> Result<Published, PublishError> {
        let hash = validate_store_path(path).map_err(|_| Integrity)?;
        // 必须在签名和发送归档前通过受信工作流、轮次、缓存包和来源检查。
        let mut items = NixCli
            .get_path_infos_typed(&[path.to_owned()])
            .await
            .map_err(|_| Integrity)?;
        if items.len() != 1 || items[0].path != path {
            return Err(Integrity);
        }
        let expected = content(&items[0]).map_err(|_| Integrity)?;
        if let Some(stored) = self.metadata.prepare(hash, &expected, &self.key).await? {
            if verified_content(&stored.entry, &self.key)
                .ok_or(Integrity)?
                .1
                != expected
            {
                return Err(MetadataError::Conflict.into());
            }
            if self.verify_archive(&stored.entry).await? != stored.manifest_digest {
                return Err(Integrity);
            }
            return Ok(stored);
        }
        ParallelExporter::batch_sign_and_inject_signatures(&mut items, &self.signing_key)
            .await
            .map_err(|_| Integrity)?;
        let item = &items[0];
        verify_private(item, &self.key).map_err(|_| Integrity)?;
        let origin = OriginMetadata {
            run_id: Some(
                self.metadata
                    .identity()
                    .run_id
                    .parse()
                    .map_err(|_| Configuration)?,
            ),
            job_id: Env::get("GITHUB_JOB"),
        };
        let exported = ParallelExporter::export_single_item_stream(
            item,
            &self.oci,
            SystemArch::detect_current(),
            Some(origin),
        )
        .await
        .map_err(|_| Archive)?;
        let entry = exported.index_entry;
        if verified_content(&entry, &self.key).ok_or(Integrity)?.1 != expected {
            return Err(Integrity);
        }
        let manifest = self.verify_archive(&entry).await?;
        verify_uploaded(&self.oci, &entry)
            .await
            .map_err(|_| Archive)?;
        let published = self.metadata.publish(entry, manifest).await?;
        if verified_content(&published.entry, &self.key)
            .ok_or(Integrity)?
            .1
            != expected
        {
            return Err(Integrity);
        }
        Ok(published)
    }
}

/// 即使发生冲突的 Runner 已退出，收尾任务仍能判定本轮失败。诊断文件只允许本人读取。
pub async fn check_round(input: &Path, diagnostics: Option<&Path>) -> Result<(), PublishError> {
    let conflicts = MetadataClient::from_actions(input)?.conflicts().await?;
    if conflicts.is_empty() {
        return Ok(());
    }
    if let Some(path) = diagnostics {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(path).map_err(|_| Configuration)?;
        to_writer(file, &conflicts).map_err(|_| Configuration)?;
    }
    Err(MetadataError::Conflict.into())
}
