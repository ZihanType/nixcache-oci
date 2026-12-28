use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    time::Duration,
};

use http::StatusCode;
use nixcache_core::{
    NarArtifact, NarDigest, UploadLedger,
    timestamp::{parse as parse_timestamp, precise_offset},
};
use serde_json::{Value, to_value};
use time::UtcDateTime;

use super::{OciClient, endpoint::compute_sha256_digest};
use crate::{
    GitHubPackageVersion, ZstdCodec,
    codec::decode_metadata,
    error::OciError,
    integrity::verify_size,
    manifest::{
        EMPTY_CONFIG_DIGEST, EMPTY_CONFIG_SIZE, NAR_MEDIA_TYPE, OCI_IMAGE_CONFIG_MEDIA_TYPE,
        OCI_IMAGE_MANIFEST_MEDIA_TYPE, OciArtifactManifest, OciDescriptor, OciImageManifest,
    },
    transport::OciTransport,
};

pub(super) const INDEX_KIND: &str = "global-index-v10";
pub(super) const LEDGER_MEDIA_TYPE: &str = "application/vnd.nixcache.upload-ledger.v3+msgpack+zstd";
pub const MANAGED_KIND: &str = "org.nixos.nixcache.managed";
const NAR_KIND: &str = "nar-v1";
const CHECK_TAG: &str = "nixcache-retention-permission-check";

pub struct RetentionClient<'a, T: OciTransport> {
    client: &'a OciClient<T>,
}

#[derive(Debug, Default)]
pub struct NarReclaimReport {
    pub removed: HashSet<NarDigest>,
    pub deleted: HashSet<NarDigest>,
    pub already_absent: HashSet<NarDigest>,
    pub remaining: usize,
}

/// 删除请求成功与此前已不存在必须分开，避免重试重复计算本次删除量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NarReclaimStatus {
    Deleted,
    AlreadyAbsent,
}

pub fn nar_tag(digest: &NarDigest) -> String {
    format!("nixcache-nar-{}", &digest.as_str()[7..])
}

impl<'a, T: OciTransport + Clone> RetentionClient<'a, T> {
    pub(super) fn new(client: &'a OciClient<T>) -> Self {
        Self { client }
    }

    async fn manifest(
        &self,
        reference: &str,
    ) -> Result<Option<(OciImageManifest, String)>, OciError> {
        match self.client.manifests().fetch_artifact(reference).await? {
            None => Ok(None),
            Some(artifact) => match artifact.manifest {
                OciArtifactManifest::Manifest(manifest) => Ok(Some((manifest, artifact.digest))),
                _ => Err(invalid(reference, "expected an OCI image manifest")),
            },
        }
    }

    pub async fn read_ledger(
        &self,
        index: &OciImageManifest,
    ) -> Result<Option<UploadLedger>, OciError> {
        let Some(layer) = index.layers.get(1) else {
            return Ok(None);
        };
        if layer.media_type != LEDGER_MEDIA_TYPE {
            return Err(invalid("ledger", "unexpected ledger layer media type"));
        }
        let bytes = self.client.blobs().get_metadata_descriptor(layer).await?;
        let raw = ZstdCodec::decompress_limited(
            &bytes,
            self.client.limits().max_index_uncompressed_bytes(),
        )?;
        let ledger: UploadLedger = decode_metadata(&raw)?;
        ledger.validate()?;
        if ledger.repo != self.client.repo() || ledger.registry != self.client.authority() {
            return Err(invalid(
                &layer.digest,
                "upload ledger belongs to another cache",
            ));
        }
        Ok(Some(ledger))
    }

    pub async fn write_ledger(&self, ledger: &UploadLedger) -> Result<OciDescriptor, OciError> {
        ledger.validate()?;
        if ledger.repo != self.client.repo() || ledger.registry != self.client.authority() {
            return Err(invalid("ledger", "upload ledger belongs to another cache"));
        }
        let (digest, size, _) = self.client.blobs().push_zstd_metadata(ledger).await?;
        Ok(OciDescriptor {
            media_type: LEDGER_MEDIA_TYPE.into(),
            digest: digest.as_str().into(),
            size,
            platform: None,
            annotations: None,
        })
    }

    /// 按正文的管理标签取回清单，核对清单字节、管理标记及其唯一归档。缺失时不补写。
    pub async fn present_manifest(
        &self,
        digest: &NarDigest,
        size: u64,
        expected: &NarDigest,
    ) -> Result<bool, OciError> {
        let Some((manifest, actual)) = self.manifest(&nar_tag(digest)).await? else {
            return Ok(false);
        };
        validate_nar(&manifest, digest, size)?;
        if actual != expected.as_str() {
            return Err(invalid(digest.as_str(), "controlled manifest changed"));
        }
        Ok(true)
    }

    /// 恢复只读取当前受控清单和归档。明确缺失允许移除相关路径，权限或校验失败则中止。
    pub async fn present_nar(
        &self,
        digest: &NarDigest,
        size: u64,
        expected: &NarDigest,
    ) -> Result<bool, OciError> {
        if !self.present_manifest(digest, size, expected).await? {
            return Ok(false);
        }
        let Some(actual) = self.client.blobs().head_size(digest.as_str()).await? else {
            return Ok(false);
        };
        verify_size(digest.as_str(), size, actual)?;
        Ok(true)
    }

    /// 旧 D1 修复流程只能认领已存在的原版，禁止补建按正文共享的旧清单。
    pub async fn restore_manifest(
        &self,
        digest: &NarDigest,
        size: u64,
        expected: &NarDigest,
    ) -> Result<bool, OciError> {
        if self.present_manifest(digest, size, expected).await? {
            Ok(false)
        } else {
            Err(invalid(NAR_KIND, "旧格式清单只读，禁止补建"))
        }
    }

    /// 只创建并删除固定的权限探测产物，不引用任何缓存 NAR。
    pub async fn check_delete_permission(&self) -> Result<(), OciError> {
        self.client.blobs().ensure_empty_config().await?;
        let candidate = artifact_manifest(
            "permission-check-v1",
            OCI_IMAGE_CONFIG_MEDIA_TYPE,
            EMPTY_CONFIG_DIGEST,
            EMPTY_CONFIG_SIZE,
        );
        let existing = self.manifest(CHECK_TAG).await?;
        let digest = if let Some((manifest, digest)) = existing {
            validate_kind(&manifest, "permission-check-v1", CHECK_TAG)?;
            if manifest.layers[0].digest != EMPTY_CONFIG_DIGEST {
                return Err(invalid(
                    CHECK_TAG,
                    "permission probe references unexpected data",
                ));
            }
            digest
        } else {
            let json = canonical_json(&to_value(candidate)?);
            self.client.manifests().put(CHECK_TAG, &json).await?;
            compute_sha256_digest(json.as_bytes())
        };
        let api = self.client.github()?;
        let versions = api.list_package_versions().await?;
        let version = versions
            .iter()
            .find(|version| {
                version.name == digest
                    && version
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.container.as_ref())
                        .is_some_and(|container| {
                            container
                                .tags
                                .as_deref()
                                .is_some_and(|tags| tags == [CHECK_TAG])
                        })
            })
            .ok_or_else(|| {
                invalid(
                    CHECK_TAG,
                    "cannot identify the exclusively owned permission probe version",
                )
            })?;
        api.delete_package_version(version.id).await?;
        if api
            .list_package_versions()
            .await?
            .iter()
            .any(|item| item.id == version.id)
        {
            return Err(invalid(
                CHECK_TAG,
                "permission probe version still exists after deletion",
            ));
        }
        Ok(())
    }

    /// 精确删除已登记、无存活引用的 NAR 版本。每次列举一次，避免逐 tag 扫描整个包。
    pub async fn reclaim_nars(
        &self,
        artifacts: &BTreeMap<NarDigest, NarArtifact>,
        live: &HashSet<NarDigest>,
        max_deletions: usize,
    ) -> Result<NarReclaimReport, OciError> {
        self.reclaim_nars_with_observer(artifacts, live, max_deletions, |_, _| {})
            .await
    }

    /// 逐项通知已发生的结果；即使后续请求失败，调用方仍可记录此前已接受的删除请求。
    pub async fn reclaim_nars_with_observer(
        &self,
        artifacts: &BTreeMap<NarDigest, NarArtifact>,
        live: &HashSet<NarDigest>,
        max_deletions: usize,
        mut observe: impl FnMut(&NarDigest, NarReclaimStatus),
    ) -> Result<NarReclaimReport, OciError> {
        if !cfg!(feature = "test-ghcr") {
            return Err(invalid(NAR_KIND, "旧格式清单只读，禁止日常回收"));
        }
        let mut report = NarReclaimReport::default();
        let candidates: Vec<_> = artifacts
            .iter()
            .filter(|(digest, _)| !live.contains(*digest))
            .collect();
        if candidates.is_empty() {
            return Ok(report);
        }
        if max_deletions == 0 {
            return Err(invalid("retention", "max deletions must be positive"));
        }
        let api = self.client.github()?;
        let versions = api.list_package_versions().await?;
        let mut deleted_ids = HashSet::new();
        for (digest, artifact) in candidates {
            if report.removed.len() >= max_deletions {
                break;
            }
            let tag = nar_tag(digest);
            let matches: Vec<_> = versions
                .iter()
                .filter(|version| version.name == artifact.manifest_digest)
                .collect();
            if matches.len() > 1 {
                return Err(invalid(&tag, "ambiguous package version digest"));
            }
            let Some(version) = matches.first() else {
                if self.manifest(&tag).await?.is_some() {
                    return Err(invalid(
                        &tag,
                        "managed manifest exists but its package version is missing",
                    ));
                }
                report.removed.insert(digest.clone());
                report.already_absent.insert(digest.clone());
                observe(digest, NarReclaimStatus::AlreadyAbsent);
                continue;
            };
            // 额外标签不延长保留期限；仍验证受控清单及内容，再删除整个版本。
            let (manifest, _) = self
                .manifest(&artifact.manifest_digest)
                .await?
                .ok_or_else(|| invalid(&tag, "managed manifest missing before deletion"))?;
            validate_nar(&manifest, digest, artifact.compressed_size)?;
            // GitHub REST 的内容操作有次级速率限制；串行间隔 1 秒，保持在 80 次/分钟以内。
            if !deleted_ids.is_empty() {
                self.client.transport().sleep(Duration::from_secs(1)).await;
            }
            let status = api.delete_package_version_status(version.id).await?;
            deleted_ids.insert(version.id);
            report.removed.insert(digest.clone());
            if status == StatusCode::NOT_FOUND {
                report.already_absent.insert(digest.clone());
                observe(digest, NarReclaimStatus::AlreadyAbsent);
            } else {
                report.deleted.insert(digest.clone());
                observe(digest, NarReclaimStatus::Deleted);
            }
        }
        if !deleted_ids.is_empty()
            && api
                .list_package_versions()
                .await?
                .iter()
                .any(|version| deleted_ids.contains(&version.id))
        {
            return Err(invalid("retention", "deleted NAR versions still exist"));
        }
        report.remaining = artifacts
            .keys()
            .filter(|digest| !live.contains(*digest) && !report.removed.contains(*digest))
            .count();
        Ok(report)
    }

    /// 失败发布可能留下已建立的 NAR 版本；只识别本工具 tag 和受控清单。
    pub async fn discover_orphan_nars(
        &self,
        live: &HashSet<NarDigest>,
        known: &mut BTreeMap<NarDigest, NarArtifact>,
        cutoff: UtcDateTime,
        versions: &[GitHubPackageVersion],
    ) -> Result<(), OciError> {
        for tag in self.client.manifests().list_tags().await?.tags {
            let Some(hex) = tag.strip_prefix("nixcache-nar-") else {
                continue;
            };
            let Ok(digest) = NarDigest::new_sha256(hex) else {
                continue;
            };
            if live.contains(&digest) || known.contains_key(&digest) {
                continue;
            }
            if let Some((manifest, manifest_digest)) = self.manifest(&tag).await? {
                validate_kind(&manifest, NAR_KIND, &tag)?;
                // 未提交的上传可能仍在进行。孤立产物也必须超过保留期，不能立即删除。
                let created = {
                    let Some(value) = versions
                        .iter()
                        .find(|version| version.name == manifest_digest)
                        .and_then(|version| version.created_at.as_deref())
                    else {
                        // 新上传的 tag 可能先于 REST 列表可见，缺少年龄依据时保留到下一轮。
                        continue;
                    };
                    parse_timestamp(value).ok_or_else(|| {
                        invalid(&tag, "invalid GHCR NAR version creation timestamp")
                    })?
                };
                if created >= cutoff {
                    continue;
                }
                let size = manifest.layers[0].size;
                validate_nar(&manifest, &digest, size)?;
                known.insert(
                    digest,
                    NarArtifact {
                        manifest_digest,
                        compressed_size: size,
                    },
                );
            }
        }
        Ok(())
    }
}

fn validate_kind(manifest: &OciImageManifest, kind: &str, target: &str) -> Result<(), OciError> {
    if manifest.layers.len() != 1
        || manifest.config.digest != EMPTY_CONFIG_DIGEST
        || manifest
            .annotations
            .as_ref()
            .and_then(|values| values.get(MANAGED_KIND))
            .map(String::as_str)
            != Some(kind)
    {
        return Err(invalid(
            target,
            "not an exclusively managed retention artifact",
        ));
    }
    Ok(())
}

pub fn validate_nar(
    manifest: &OciImageManifest,
    digest: &NarDigest,
    size: u64,
) -> Result<(), OciError> {
    validate_kind(manifest, NAR_KIND, digest.as_str())?;
    let layer = &manifest.layers[0];
    if manifest.config.size != EMPTY_CONFIG_SIZE
        || manifest.config.platform.is_some()
        || manifest.config.annotations.is_some()
        || manifest
            .annotations
            .as_ref()
            .is_none_or(|notes| notes.len() != 1)
        || layer.annotations.is_some()
        || layer.platform.is_some()
        || size == 0
        || layer.digest != digest.as_str()
        || layer.size != size
        || layer.media_type != NAR_MEDIA_TYPE
    {
        return Err(invalid(
            digest.as_str(),
            "NAR artifact does not match the payload",
        ));
    }
    Ok(())
}

pub(super) fn artifact_manifest(
    kind: &str,
    media_type: &str,
    digest: &str,
    size: u64,
) -> OciImageManifest {
    let mut annotations = HashMap::from([(MANAGED_KIND.into(), kind.into())]);
    annotations.insert(
        "org.opencontainers.image.created".into(),
        precise_offset(UtcDateTime::now()),
    );
    if let Ok(repository) = env::var("GITHUB_REPOSITORY") {
        annotations.insert(
            "org.opencontainers.image.source".into(),
            format!("https://github.com/{repository}"),
        );
    }
    OciImageManifest {
        schema_version: 2,
        media_type: OCI_IMAGE_MANIFEST_MEDIA_TYPE.into(),
        config: OciDescriptor {
            media_type: OCI_IMAGE_CONFIG_MEDIA_TYPE.into(),
            digest: EMPTY_CONFIG_DIGEST.into(),
            size: EMPTY_CONFIG_SIZE,
            platform: None,
            annotations: None,
        },
        layers: vec![OciDescriptor {
            media_type: media_type.into(),
            digest: digest.into(),
            size,
            platform: None,
            annotations: None,
        }],
        annotations: Some(annotations),
    }
}

// 对象键排序，避免 HashMap 的随机顺序产生同一产物的多个清单版本。
pub(super) fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(values) => {
            let sorted: BTreeMap<_, _> = values.iter().collect();
            format!(
                "{{{}}}",
                sorted
                    .into_iter()
                    .map(|(key, value)| format!(
                        "{}:{}",
                        Value::String(key.clone()),
                        canonical_json(value)
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        _ => value.to_string(),
    }
}

fn invalid(target: &str, details: &str) -> OciError {
    OciError::InvalidDescriptor {
        target: target.into(),
        details: details.into(),
    }
}

#[cfg(feature = "test-ghcr")]
use crate::MockRouterTransport;

// v13 样本只能写到内存注册表。正式客户端没有旧清单创建入口。
#[cfg(feature = "test-ghcr")]
impl RetentionClient<'_, MockRouterTransport> {
    /// 刚完成上传时无需再次 HEAD；迁移或恢复时必须验证 payload 仍存在。
    pub async fn ensure_nar(
        &self,
        digest: &NarDigest,
        size: u64,
        verify_blob: bool,
    ) -> Result<NarArtifact, OciError> {
        if size == 0 {
            return Err(invalid(
                digest.as_str(),
                "NAR compressed size must be positive",
            ));
        }
        if verify_blob {
            let actual = self
                .client
                .blobs()
                .head_size(digest.as_str())
                .await?
                .ok_or_else(|| OciError::BlobNotFound {
                    digest: digest.to_string(),
                })?;
            verify_size(digest.as_str(), size, actual)?;
        }
        let tag = nar_tag(digest);
        if let Some((manifest, manifest_digest)) = self.manifest(&tag).await? {
            validate_nar(&manifest, digest, size)?;
            return Ok(NarArtifact {
                manifest_digest,
                compressed_size: size,
            });
        }
        let json = self.nar_manifest(digest, size)?;
        self.client.manifests().put(&tag, &json).await?;
        // PUT 成功不代表标签已可读。只在首次创建后回读，已有清单在上面已核实。
        let manifest_digest = compute_sha256_digest(json.as_bytes());
        let expected = NarDigest::parse(&manifest_digest)?;
        if !self.present_manifest(digest, size, &expected).await? {
            return Err(invalid(digest.as_str(), "missing uploaded manifest"));
        }
        Ok(NarArtifact {
            manifest_digest,
            compressed_size: size,
        })
    }

    fn nar_manifest(&self, digest: &NarDigest, size: u64) -> Result<String, OciError> {
        let mut manifest = artifact_manifest(NAR_KIND, NAR_MEDIA_TYPE, digest.as_str(), size);
        manifest.validate_for(self.client.limits(), &nar_tag(digest))?;
        // 清单仅由内容决定。两个上传者同时看到 tag 缺失，也只能创建同一个版本。
        // GHCR 孤立版本的年龄使用服务端 created_at，不把当前时间或运行仓库写入清单。
        manifest.annotations = Some(HashMap::from([(MANAGED_KIND.into(), NAR_KIND.into())]));
        Ok(canonical_json(&to_value(&manifest)?))
    }
}
