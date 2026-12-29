//! 受控清单只描述一条私有路径。根据同一份 narinfo 重建清单，可离线核对索引中的身份。
use crate::error::DescriptorError;
use std::{
    collections::{BTreeMap, BTreeSet},
    slice::from_ref,
};

use nixcache_core::json::{JsonError, from_str};
use nixcache_core::{
    CoreError, IndexEntry, IndexEntryFields, NarDigest, NarInfo, PathManifest, StoreHash,
    metadata::verified_content, signature::verify_signature, timestamp, validate_store_path,
};
use serde::Deserialize;
use time::UtcDateTime;

use super::{
    OciClient,
    retention::{MANAGED_KIND, ManagedKind, artifact_manifest},
};
use crate::{
    ContentDigest, DescriptorMediaType as Media, OciError, OciImageManifest, OciTransport,
    backend::ghcr::PACKAGE_SUFFIX,
};

pub const PATH_PREFIX: &str = "nixcache-path-";

const NARINFO: &str = "org.nixos.nixcache.narinfo";
const BINDING: &str = "org.nixos.nixcache.binding";

pub enum PathCandidate {
    Verified(StoreHash, Box<IndexEntry>),
    Damaged(BTreeSet<StoreHash>),
    Other,
}

pub struct PathClient<'a, T: OciTransport> {
    client: &'a OciClient<T>,
}

fn tag(hash: &StoreHash, digest: &NarDigest) -> String {
    // OCI 标签用完整的路径哈希和压缩正文 SHA-256，省去摘要算法前缀中的冒号。
    format!(
        "{PATH_PREFIX}{hash}-{}",
        digest.trim_start_matches("sha256:")
    )
}

impl<'a, T: OciTransport + Clone> PathClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    fn message(&self, text: &str) -> String {
        // 与标准 Nix 的 “1;” 指纹分域。归属由目标客户端决定，不能由待验清单指定。
        format!(
            "nixcache/path-manifest/v1\n{}/{}/{PACKAGE_SUFFIX}\n{text}",
            self.client.authority(),
            self.client.repo()
        )
    }

    fn body(&self, entry: &IndexEntry, binding: &str) -> Result<String, OciError> {
        let size = entry
            .narinfo_meta
            .file_size
            .ok_or_else(|| OciError::from(DescriptorError::NoFileSize))?;
        let mut manifest = artifact_manifest(
            ManagedKind::Path,
            Media::Nar,
            ContentDigest::parse(entry.nar_digest.as_str())?,
            size,
        );
        // 平台、构建轮次、创建时间和上传者不能改变同一路径版本的清单。
        manifest.annotations = Some(BTreeMap::from([
            (MANAGED_KIND.into(), ManagedKind::Path.as_str().into()),
            (NARINFO.into(), entry.to_narinfo_string()),
            (BINDING.into(), binding.into()),
        ]));
        manifest.validate_for(self.client.limits(), ManagedKind::Path.as_str())?;
        Ok(manifest.canonical_json().map_err(JsonError::Encode)?)
    }

    /// 不访问网络。只接受可信 Nix 签名和同一密钥对本包完整 narinfo 的独立签名。
    pub fn verify(&self, entry: &IndexEntry, key: &str) -> Result<StoreHash, OciError> {
        let (hash, _) = verified_content(entry, key)
            .ok_or_else(|| OciError::from(DescriptorError::Signature))?;
        let proof = entry
            .manifest
            .as_ref()
            .ok_or_else(|| OciError::from(DescriptorError::NoProof))?;
        let message = self.message(&entry.to_narinfo_string());
        verify_signature(key, &message, from_ref(&proof.binding))
            .ok_or_else(|| OciError::from(DescriptorError::Binding))?;
        let body = self.body(entry, &proof.binding)?;
        if ContentDigest::from_bytes(body.as_bytes()).as_str() != proof.digest.as_str() {
            return Err(OciError::from(DescriptorError::ProofDigest));
        }
        Ok(hash)
    }

    /// 按原路径和压缩版本重读标签，禁止用同一正文的另一份路径清单替代。
    pub async fn present(
        &self,
        hash: &StoreHash,
        archive: &NarDigest,
        expected: &NarDigest,
        key: &str,
    ) -> Result<bool, OciError> {
        if let Some(stored) = self.read(&tag(hash, archive), key).await? {
            return Ok(stored
                .manifest
                .as_ref()
                .is_some_and(|proof| proof.digest == *expected));
        }
        // 重建可选中已失去标签的版本。只在标签明确不存在时按冻结摘要复验原件。
        let Some(raw) = self.client.manifests().get(expected.as_str()).await? else {
            return Ok(false);
        };
        let (actual, entry) = self.decode(&raw, key)?;
        Ok(actual == *hash && entry.nar_digest == *archive)
    }

    /// 重建时只依赖注册表和独立的信任根。不能凭清单推断原发布时刻、来源平台或保留期。
    /// 此处只验证清单，调用方还须按摘要去重核实正文存在性和大小。
    pub async fn read(&self, reference: &str, key: &str) -> Result<Option<IndexEntry>, OciError> {
        let (path, hex) = reference
            .strip_prefix(PATH_PREFIX)
            .and_then(|s| s.split_once('-'))
            .ok_or_else(|| OciError::from(DescriptorError::Tag))?;
        let hash = StoreHash::parse(path)?;
        let digest = NarDigest::new_sha256(hex)?;
        if reference != tag(&hash, &digest) {
            return Err(OciError::from(DescriptorError::NoncanonicalTag));
        }
        let Some(raw) = self.client.manifests().get(reference).await? else {
            return Ok(None);
        };
        let (actual, entry) = self.decode(&raw, key)?;
        if actual != hash || entry.nar_digest != digest {
            return Err(OciError::from(DescriptorError::TagMismatch));
        }
        Ok(Some(entry))
    }

    /// 同一受控清单可能已经没有标签。不能从损坏清单接受任何内容，只保留可识别的路径哈希来阻断回源。
    pub fn candidate(&self, raw: &str, labels: &BTreeSet<String>, key: &str) -> PathCandidate {
        let tags = labels.iter().filter(|name| name.starts_with(PATH_PREFIX));
        if let Ok((hash, entry)) = self.decode(raw, key) {
            let expected = tag(&hash, &entry.nar_digest);
            if tags.clone().all(|name| *name == expected) {
                return PathCandidate::Verified(hash, Box::new(entry));
            }
        }
        // 损坏清单只能提取候选路径以阻断错误回源，绝不能据此恢复内容。
        #[derive(Deserialize)]
        struct Hints {
            #[serde(rename = "org.nixos.nixcache.narinfo")]
            narinfo: Option<String>,
            #[serde(rename = "org.nixos.nixcache.managed")]
            managed: Option<String>,
        }
        #[derive(Deserialize)]
        struct Envelope {
            annotations: Option<Hints>,
        }
        let notes = from_str::<Envelope>(raw).ok().and_then(|m| m.annotations);
        let info = notes.as_ref().and_then(|n| n.narinfo.as_deref());
        if info.is_none()
            && notes.as_ref().and_then(|n| n.managed.as_deref()) != Some(ManagedKind::Path.as_str())
            && tags.clone().next().is_none()
        {
            return PathCandidate::Other;
        }
        let mut hashes = BTreeSet::new();
        for name in tags {
            if let Some((hash, _)) = name[PATH_PREFIX.len()..].split_once('-')
                && let Ok(hash) = StoreHash::parse(hash)
            {
                hashes.insert(hash);
            }
        }
        if let Some(info) = info {
            for line in info.lines() {
                if let Some(path) = line.trim().strip_prefix("StorePath:")
                    && let Ok(hash) = validate_store_path(path.trim())
                {
                    hashes.insert(hash);
                }
            }
        }
        PathCandidate::Damaged(hashes)
    }

    /// 完整枚举可能包含无标签版本。只从经传输校验的原文读取，仍按本包身份验证规范字节。
    fn decode(&self, raw: &str, key: &str) -> Result<(StoreHash, IndexEntry), OciError> {
        let manifest: OciImageManifest = from_str(raw)?;
        manifest.validate_for(self.client.limits(), ManagedKind::Path.as_str())?;
        let [layer] = manifest.layers.as_slice() else {
            return Err(OciError::from(DescriptorError::PathLayer));
        };
        let digest = NarDigest::parse(layer.digest.as_str())?;
        let notes = manifest
            .annotations
            .ok_or_else(|| OciError::from(DescriptorError::NoAnnotations))?;
        let text = notes
            .get(NARINFO)
            .ok_or_else(|| OciError::from(DescriptorError::NoNarinfo))?;
        let binding = notes
            .get(BINDING)
            .ok_or_else(|| OciError::from(DescriptorError::NoBinding))?;
        let info = NarInfo::parse(text).map_err(CoreError::from)?;
        let (_, name) = info
            .store_path
            .split_once('-')
            .ok_or_else(|| OciError::from(DescriptorError::StorePath))?;
        let name = name.to_owned();
        let (narinfo_meta, nar_size) = info.into_meta();
        let entry = IndexEntry::try_from(IndexEntryFields {
            name,
            narinfo_meta,
            nar_size,
            nar_digest: digest,
            manifest: Some(PathManifest::try_new(
                NarDigest::parse(ContentDigest::from_bytes(raw.as_bytes()).as_str())?,
                binding.clone(),
            )?),
            added: timestamp::seconds_z(UtcDateTime::now()),
            system: None,
            origin: None,
        })?;
        // 用唯一的规范清单对照原始字节摘要，连同管理标记、空配置、唯一层和末尾换行一起核对。
        Ok((self.verify(&entry, key)?, entry))
    }

    /// 仅复用已验签的原始绑定重建同一清单；调用方须先下载并核验正文。
    pub async fn restore(&self, entry: &IndexEntry, key: &str) -> Result<bool, OciError> {
        let hash = self.verify(entry, key)?;
        let proof = entry
            .manifest
            .as_ref()
            .ok_or_else(|| OciError::from(DescriptorError::NoBinding))?;
        let tag = tag(&hash, &entry.nar_digest);
        let mut created = false;
        if self.read(&tag, key).await?.is_none() {
            let body = self.body(entry, &proof.binding)?;
            created = self.client.manifests().create(&tag, &body).await?;
        }
        if !self
            .present(&hash, &entry.nar_digest, &proof.digest, key)
            .await?
        {
            return Err(OciError::from(DescriptorError::Restore));
        }
        Ok(created)
    }

    /// 只允许受信上传者在核实正文后签署路径清单。标签冲突时回读，禁止覆盖。
    pub async fn publish(
        &self,
        entry: &mut IndexEntry,
        key: &str,
        sign: impl FnOnce(&str) -> String,
    ) -> Result<(), OciError> {
        entry.validate_structure()?;
        let (hash, _) = verified_content(entry, key)
            .ok_or_else(|| OciError::from(DescriptorError::Signature))?;
        let tag = tag(&hash, &entry.nar_digest);
        let stored = match self.read(&tag, key).await? {
            Some(existing) => existing,
            None => {
                let message = self.message(&entry.to_narinfo_string());
                let binding = sign(&message);
                verify_signature(key, &message, from_ref(&binding))
                    .ok_or_else(|| OciError::from(DescriptorError::BadBinding))?;
                let body = self.body(entry, &binding)?;
                let created = self.client.manifests().create(&tag, &body).await?;
                let actual = self
                    .read(&tag, key)
                    .await?
                    .ok_or_else(|| OciError::from(DescriptorError::NotVisible))?;
                if created
                    && actual.manifest.as_ref().is_none_or(|proof| {
                        proof.digest.as_str() != ContentDigest::from_bytes(body.as_bytes()).as_str()
                    })
                {
                    return Err(OciError::from(DescriptorError::ReadMismatch));
                }
                actual
            }
        };
        // 同一路径可在不同机器上带有额外签名或不同的构建来源。复用前仍须核对全部内容身份。
        if entry.fingerprint() != stored.fingerprint()
            || entry.narinfo_meta.file_size != stored.narinfo_meta.file_size
        {
            return Err(OciError::from(DescriptorError::Existing));
        }
        entry.adopt_manifest(stored)?;
        Ok(())
    }
}
