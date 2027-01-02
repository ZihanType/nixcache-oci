//! 受控清单只描述一条私有路径。根据同一份 narinfo 重建清单，可离线核对索引中的身份。
use std::{collections::BTreeSet, num::NonZeroU64, slice::from_ref};

use error2::prelude::*;
use nixcache_core::{
    IndexEntry, IndexEntryFields, NarDigest, NarInfo, NixSignature, PathManifest, PublicKey,
    StoreHash, StorePath, Timestamp,
    error::core_error,
    json::from_str,
    metadata::{SignedEntry, verified_content},
    signature::verify_signature,
    widen,
};
use serde::Deserialize;
use time::UtcDateTime;

use super::{
    OciClient, RawManifest,
    manifest::ManifestUpload,
    retention::{ManagedKind, artifact_manifest},
};
use crate::{
    ContentDigest, DescriptorMediaType as Media, OciError, OciImageManifest, OciTag, OciTransport,
    backend::ghcr::PACKAGE_SUFFIX,
    error::{descriptor_error, oci_error},
};

pub const PATH_PREFIX: &str = "nixcache-path-";

const NARINFO: &str = "org.nixos.nixcache.narinfo";
const BINDING: &str = "org.nixos.nixcache.binding";

/// 只有验签、核对标签和原文摘要后才能得到候选。路径身份不能由调用者指定。
///
/// ~~~compile_fail
/// use nixcache_ghcr::{IndexEntry, StoreHash, client::PathCandidate};
/// fn forge(hash: StoreHash, entry: IndexEntry) -> PathCandidate {
///     PathCandidate::Verified(hash, Box::new(entry))
/// }
/// ~~~
#[must_use]
pub struct VerifiedPath {
    hash: StoreHash,
    entry: Box<IndexEntry>,
    size: NonZeroU64,
    digest: NarDigest,
}

impl VerifiedPath {
    pub fn size(&self) -> NonZeroU64 {
        self.size
    }

    pub fn digest(&self) -> &NarDigest {
        &self.digest
    }

    pub fn into_parts(self) -> (StoreHash, IndexEntry) {
        (self.hash, *self.entry)
    }
}

#[must_use]
pub enum PathCandidate {
    Verified(VerifiedPath),
    Damaged(BTreeSet<StoreHash>),
    Other,
}

/// 离线核实的路径与本包清单。标签归属和远端存在性仍须分别核实。
#[must_use]
pub struct VerifiedManifest<'a> {
    signed: SignedEntry<'a>,
    proof: &'a PathManifest,
    body: ManifestUpload,
}

impl<'a> VerifiedManifest<'a> {
    pub fn hash(&self) -> &StoreHash {
        self.signed.hash()
    }

    pub fn entry(&self) -> &'a IndexEntry {
        self.signed.entry()
    }

    pub fn digest(&self) -> &'a NarDigest {
        &self.proof.digest
    }

    pub fn size(&self) -> NonZeroU64 {
        self.signed.size()
    }
}

pub struct PathClient<'a, T: OciTransport> {
    client: &'a OciClient<T>,
}

fn tag(hash: &StoreHash, digest: &NarDigest) -> OciTag {
    // OCI 标签用完整的路径哈希和压缩正文 SHA-256，省去摘要算法前缀中的冒号。
    format!(
        "{PATH_PREFIX}{hash}-{}",
        digest.trim_start_matches("sha256:")
    )
    .parse()
    .expect("固定前缀、路径哈希与十六进制 SHA-256 能组成合法 OCI 标签")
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

    fn body(
        &self,
        signed: &SignedEntry<'_>,
        binding: &NixSignature,
    ) -> Result<ManifestUpload, OciError> {
        let entry = signed.entry();
        let mut manifest = artifact_manifest(
            ManagedKind::Path,
            Media::Nar,
            ContentDigest::from(&entry.nar_digest),
            signed.size().get(),
        );
        // 平台、构建轮次、创建时间和上传者不能改变同一路径版本的清单。
        manifest.annotate(NARINFO, entry.to_narinfo_string());
        manifest.annotate(BINDING, binding.to_string());
        manifest
            .validate_for(self.client.limits(), ManagedKind::Path.as_str())
            .attach()?;
        ManifestUpload::canonical(manifest).attach()
    }

    /// 不访问网络。只接受可信 Nix 签名和同一密钥对本包完整 narinfo 的独立签名。
    pub fn verify<'e>(
        &self,
        entry: &'e IndexEntry,
        key: &PublicKey,
    ) -> Result<VerifiedManifest<'e>, OciError> {
        let signed = verified_content(entry, key)
            .context(descriptor_error::Signature2)
            .context(oci_error::InvalidDescriptor2)?;
        let proof = entry
            .manifest
            .as_ref()
            .context(descriptor_error::NoProof2)
            .context(oci_error::InvalidDescriptor2)?;
        let message = self.message(&entry.to_narinfo_string());
        let binding = verify_signature(key, &message, from_ref(&proof.binding))
            .context(descriptor_error::Binding2)
            .context(oci_error::InvalidDescriptor2)?;
        let body = self.body(&signed, binding).attach()?;
        let expected = ContentDigest::from(&proof.digest);
        if body.raw().digest() != &expected {
            return Err(descriptor_error::ProofDigest2 {
                expected,
                actual: body.raw().digest().clone(),
            }
            .build()
            .context(oci_error::InvalidDescriptor2));
        }
        Ok(VerifiedManifest {
            signed,
            proof,
            body,
        })
    }

    /// 按原路径和压缩版本重读标签，禁止用同一正文的另一份路径清单替代。
    pub async fn present(
        &self,
        hash: &StoreHash,
        archive: &NarDigest,
        expected: &NarDigest,
        key: &PublicKey,
    ) -> Result<bool, OciError> {
        if let Some(stored) = self.read(&tag(hash, archive), key).await.attach()? {
            let proof = stored
                .manifest
                .as_ref()
                .context(descriptor_error::NoProof2)
                .context(oci_error::InvalidDescriptor2)?;
            if proof.digest != *expected {
                return Err(descriptor_error::ProofDigest2 {
                    expected: ContentDigest::from(expected),
                    actual: ContentDigest::from(&proof.digest),
                }
                .build()
                .context(oci_error::InvalidDescriptor2));
            }
            return Ok(true);
        }
        // 重建可选中已失去标签的版本。只在标签明确不存在时按冻结摘要复验原件。
        let Some(raw) = self
            .client
            .manifests()
            .get_with_digest(&ContentDigest::from(expected))
            .await
            .attach()?
        else {
            return Ok(false);
        };
        let (actual, entry) = self.decode(&raw, key).attach()?.into_parts();
        if actual != *hash || entry.nar_digest != *archive {
            return Err(descriptor_error::TagMismatch2 {
                expected: tag(hash, archive),
                actual: tag(&actual, &entry.nar_digest),
            }
            .build()
            .context(oci_error::InvalidDescriptor2));
        }
        Ok(true)
    }

    /// 重建时只依赖注册表和独立的信任根。不能凭清单推断原发布时刻、来源平台或保留期。
    /// 此处只验证清单，调用方还须按摘要去重核实正文存在性和大小。
    pub async fn read(
        &self,
        reference: &OciTag,
        key: &PublicKey,
    ) -> Result<Option<IndexEntry>, OciError> {
        let (path, hex) = reference
            .as_str()
            .strip_prefix(PATH_PREFIX)
            .and_then(|s| s.split_once('-'))
            .ok_or_else(|| {
                descriptor_error::Tag2 {
                    tag: reference.clone(),
                }
                .build()
            })
            .context(oci_error::InvalidDescriptor2)?;
        let hash = StoreHash::parse(path)
            .context(descriptor_error::TagHash2 {
                tag: reference.clone(),
            })
            .context(oci_error::InvalidDescriptor2)?;
        let digest = NarDigest::new_sha256(hex)
            .context(descriptor_error::TagArchive2 {
                tag: reference.clone(),
            })
            .context(oci_error::InvalidDescriptor2)?;
        let canonical = tag(&hash, &digest);
        if *reference != canonical {
            return Err(descriptor_error::NoncanonicalTag2 {
                tag: reference.clone(),
                canonical,
            }
            .build()
            .context(oci_error::InvalidDescriptor2));
        }
        let Some(raw) = self
            .client
            .manifests()
            .get_with_digest(&canonical)
            .await
            .attach()?
        else {
            return Ok(None);
        };
        let (actual, entry) = self.decode(&raw, key).attach()?.into_parts();
        if actual != hash || entry.nar_digest != digest {
            return Err(descriptor_error::TagMismatch2 {
                expected: canonical,
                actual: tag(&actual, &entry.nar_digest),
            }
            .build()
            .context(oci_error::InvalidDescriptor2));
        }
        Ok(Some(entry))
    }

    /// 同一受控清单可能已经没有标签。不能从损坏清单接受任何内容，只保留可识别的路径哈希来阻断回源。
    pub fn candidate(
        &self,
        raw: &RawManifest,
        labels: &BTreeSet<OciTag>,
        key: &PublicKey,
    ) -> PathCandidate {
        let tags = labels
            .iter()
            .filter(|name| name.as_str().starts_with(PATH_PREFIX));
        if let Ok(verified) = self.decode(raw, key) {
            let expected = tag(&verified.hash, &verified.entry.nar_digest);
            if tags.clone().all(|name| *name == expected) {
                return PathCandidate::Verified(verified);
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
        #[expect(
            clippy::disallowed_methods,
            reason = "清单已被拒绝，仅尝试提取隔离提示，无法读取注解时仍检查路径标签"
        )]
        let notes = from_str::<Envelope>(raw.body())
            .ok()
            .and_then(|m| m.annotations);
        let info = notes.as_ref().and_then(|n| n.narinfo.as_deref());
        if info.is_none()
            && notes.as_ref().and_then(|n| n.managed.as_deref()) != Some(ManagedKind::Path.as_str())
            && tags.clone().next().is_none()
        {
            return PathCandidate::Other;
        }
        let mut hashes = BTreeSet::new();
        for name in tags {
            if let Some((hash, _)) = name.as_str()[PATH_PREFIX.len()..].split_once('-')
                && let Ok(hash) = StoreHash::parse(hash)
            {
                hashes.insert(hash);
            }
        }
        if let Some(info) = info {
            for line in info.lines() {
                if let Some(path) = line.trim().strip_prefix("StorePath:")
                    && let Ok(path) = StorePath::parse(path.trim())
                {
                    hashes.insert(path.hash().clone());
                }
            }
        }
        PathCandidate::Damaged(hashes)
    }

    /// 完整枚举可能包含无标签版本。只从经传输校验的原文读取，仍按本包身份验证规范字节。
    fn decode(&self, raw: &RawManifest, key: &PublicKey) -> Result<VerifiedPath, OciError> {
        let actual = widen(raw.body().len());
        let limit = self.client.limits().max_manifest_bytes();
        if actual > limit {
            return oci_error::SizeLimitExceeded2 {
                target: raw.digest().to_string(),
                actual,
                limit,
            }
            .fail();
        }
        let manifest: OciImageManifest = from_str(raw.body()).context(oci_error::Json2)?;
        manifest
            .validate_for(self.client.limits(), ManagedKind::Path.as_str())
            .attach()?;
        let [layer] = manifest.layers() else {
            return Err(descriptor_error::PathLayer2
                .build()
                .context(oci_error::InvalidDescriptor2));
        };
        let digest = NarDigest::parse(layer.digest.as_str())
            .context(core_error::Type2)
            .context(oci_error::Core2)?;
        let notes = manifest
            .annotations()
            .context(descriptor_error::NoAnnotations2)
            .context(oci_error::InvalidDescriptor2)?;
        let text = notes
            .get(NARINFO)
            .context(descriptor_error::NoNarinfo2)
            .context(oci_error::InvalidDescriptor2)?;
        let binding = notes
            .get(BINDING)
            .context(descriptor_error::NoBinding2)
            .context(oci_error::InvalidDescriptor2)?;
        let info = NarInfo::parse(text)
            .context(core_error::NarInfoParse2)
            .context(oci_error::Core2)?;
        let name = info.store_path.name().to_owned();
        let (narinfo_meta, nar_size) = info.into_meta();
        let entry = IndexEntry::try_from(IndexEntryFields {
            name,
            narinfo_meta,
            nar_size,
            nar_digest: digest,
            manifest: Some(
                PathManifest::try_new(
                    NarDigest::parse(raw.digest().as_str())
                        .context(core_error::Type2)
                        .context(oci_error::Core2)?,
                    binding.clone(),
                )
                .context(oci_error::Core2)?,
            ),
            added: Timestamp::seconds(UtcDateTime::now())
                .context(core_error::Type2)
                .context(oci_error::Core2)?,
            system: None,
            origin: None,
        })
        .context(oci_error::Core2)?;
        // 用唯一的规范清单对照原始字节摘要，连同管理标记、空配置、唯一层和末尾换行一起核对。
        let verified = self.verify(&entry, key).attach()?;
        Ok(VerifiedPath {
            hash: verified.hash().clone(),
            size: verified.size(),
            digest: verified.digest().clone(),
            entry: Box::new(entry),
        })
    }

    /// 仅复用已验签的原始绑定重建同一清单；调用方须先下载并核验正文。
    pub(crate) async fn restore(
        &self,
        entry: &IndexEntry,
        key: &PublicKey,
    ) -> Result<bool, OciError> {
        let VerifiedManifest {
            signed,
            proof,
            body,
        } = self.verify(entry, key).attach()?;
        let digest = &signed.entry().nar_digest;
        let tag = tag(signed.hash(), digest);
        let mut created = false;
        if self.read(&tag, key).await.attach()?.is_none() {
            created = self.client.manifests().create(&tag, &body).await.attach()?;
        }
        if !self
            .present(signed.hash(), digest, &proof.digest, key)
            .await
            .attach()?
        {
            return Err(descriptor_error::Restore2 { tag }
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        Ok(created)
    }

    /// 只允许受信上传者在核实正文后签署路径清单。标签冲突时回读，禁止覆盖。
    pub(crate) async fn publish(
        &self,
        entry: &mut IndexEntry,
        key: &PublicKey,
        sign: impl FnOnce(&str) -> NixSignature,
    ) -> Result<(), OciError> {
        let signed = verified_content(entry, key)
            .context(descriptor_error::Signature2)
            .context(oci_error::InvalidDescriptor2)?;
        let tag = tag(signed.hash(), &signed.entry().nar_digest);
        let stored = match self.read(&tag, key).await.attach()? {
            Some(existing) => existing,
            None => {
                let message = self.message(&entry.to_narinfo_string());
                let binding = sign(&message);
                let verified = verify_signature(key, &message, from_ref(&binding))
                    .context(descriptor_error::BadBinding2)
                    .context(oci_error::InvalidDescriptor2)?;
                let body = self.body(&signed, verified).attach()?;
                let created = self.client.manifests().create(&tag, &body).await.attach()?;
                let actual = self
                    .read(&tag, key)
                    .await
                    .attach()?
                    .ok_or_else(|| descriptor_error::NotVisible2 { tag: tag.clone() }.build())
                    .context(oci_error::InvalidDescriptor2)?;
                if created {
                    let proof = actual
                        .manifest
                        .as_ref()
                        .context(descriptor_error::NoProof2)
                        .context(oci_error::InvalidDescriptor2)?;
                    let observed = ContentDigest::from(&proof.digest);
                    if body.raw().digest() != &observed {
                        return Err(descriptor_error::ReadMismatch2 {
                            tag,
                            expected: body.raw().digest().clone(),
                            actual: observed,
                        }
                        .build()
                        .context(oci_error::InvalidDescriptor2));
                    }
                }
                actual
            }
        };
        // 同一路径可在不同机器上带有额外签名或不同的构建来源。复用前仍须核对全部内容身份。
        if signed.fingerprint() != stored.fingerprint()
            || Some(signed.size()) != stored.narinfo_meta.file_size
        {
            return Err(descriptor_error::Existing2 { tag }
                .build()
                .context(oci_error::InvalidDescriptor2));
        }
        entry.adopt_manifest(stored).context(oci_error::Core2)?;
        Ok(())
    }
}
