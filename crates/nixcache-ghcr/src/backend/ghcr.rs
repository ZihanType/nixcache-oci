use std::{
    collections::HashSet,
    sync::atomic::{AtomicU8, Ordering},
};

use http::{HeaderMap, HeaderValue, StatusCode};
use nixcache_core::json::from_slice;
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::{error::OciError, token::SecretToken, transport::OciTransport};

const MAX_GITHUB_API_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

pub const GHCR_HOST: &str = "ghcr.io";
pub(crate) const PACKAGE_SUFFIX: &str = "nix-cache";

enum Operation {
    Read,
    List,
    DeleteVersion,
    DeletePackage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Private,
    Public,
    Internal,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Public => "public",
            Self::Internal => "internal",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct PackageOwner {
    pub(crate) id: u64,
    pub(crate) login: String,
    #[serde(rename = "type")]
    pub(crate) kind: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Package {
    pub(crate) id: u64,
    name: String,
    package_type: String,
    pub(crate) owner: PackageOwner,
    pub(crate) visibility: Visibility,
    pub(crate) version_count: usize,
}

/// 输入始终是仓库名，缓存包路径由客户端追加。
pub fn canonical_repository(repo: &str) -> Result<String, OciError> {
    if let Some((owner, name)) = repo.split_once('/')
        && !owner.is_empty()
        && !matches!(name, "" | "." | "..")
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Ok(repo.to_ascii_lowercase());
    }
    Err(OciError::InvalidRepository)
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq)]
pub struct GitHubContainerMetadata {
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq)]
pub struct GitHubPackageVersionMetadata {
    #[serde(default)]
    pub container: Option<GitHubContainerMetadata>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq)]
pub struct GitHubPackageVersion {
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub metadata: Option<GitHubPackageVersionMetadata>,
}

/// GitHub Packages REST API 专用客户端 (处理 GHCR 上的包版本与 Tag 物理删除)
pub struct GitHubPackagesClient<T: OciTransport> {
    transport: T,
    token: SecretToken,
    owner: String,
    package_name: String,
    /// 0 = 未知 (首次探测), 1 = 组织 (orgs), 2 = 用户 (users)
    owner_type: AtomicU8,
    #[cfg(feature = "test-ghcr")]
    test_api: Option<String>,
}

impl<T: OciTransport + Clone> Clone for GitHubPackagesClient<T> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            token: self.token.clone(),
            owner: self.owner.clone(),
            package_name: self.package_name.clone(),
            owner_type: AtomicU8::new(self.owner_type.load(Ordering::Relaxed)),
            #[cfg(feature = "test-ghcr")]
            test_api: self.test_api.clone(),
        }
    }
}

impl<T: OciTransport> GitHubPackagesClient<T> {
    /// 构造 GitHubPackagesClient 实例
    pub fn new(transport: T, token: &str, repo_path: &str) -> Result<Self, OciError> {
        let repo = canonical_repository(repo_path)?;
        let (owner, name) = repo.split_once('/').expect("validated owner/repo");
        Ok(Self {
            transport,
            token: SecretToken::new(token),
            owner: owner.into(),
            package_name: format!("{name}%2F{PACKAGE_SUFFIX}"),
            owner_type: AtomicU8::new(0),
            #[cfg(feature = "test-ghcr")]
            test_api: None,
        })
    }

    #[cfg(feature = "test-ghcr")]
    pub(crate) fn loopback(mut self, port: u16) -> Self {
        self.test_api = Some(format!("http://127.0.0.1:{port}"));
        self
    }

    /// 未授权的私有包也可能返回 404。调用方不能由此推断可以覆盖生产索引。
    pub async fn visibility(&self) -> Result<Option<Visibility>, OciError> {
        Ok(self.package().await?.map(|package| package.visibility))
    }

    pub(crate) async fn package(&self) -> Result<Option<Package>, OciError> {
        for org in [true, false] {
            let (status, _, body) = self
                .transport
                .get(
                    &self.format_url(org, ""),
                    self.get_headers(),
                    MAX_GITHUB_API_RESPONSE_BYTES,
                )
                .await?;
            if status == StatusCode::NOT_FOUND {
                continue;
            }
            if !status.is_success() {
                return Err(self.handle_status_error(Operation::Read, status));
            }
            let package: Package = from_slice(&body).map_err(|_| OciError::PackageUnverified)?;
            if package.name != self.package_name.replace("%2F", "/")
                || package.package_type != "container"
                || package.id == 0
                || package.owner.id == 0
                || !package.owner.login.eq_ignore_ascii_case(&self.owner)
                || package.owner.kind != if org { "Organization" } else { "User" }
            {
                return Err(OciError::PackageUnverified);
            }
            self.owner_type
                .store(if org { 1 } else { 2 }, Ordering::Relaxed);
            return Ok(Some(package));
        }
        Ok(None)
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    fn get_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "Accept",
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "X-GitHub-Api-Version",
            HeaderValue::from_static("2022-11-28"),
        );
        headers.insert("User-Agent", HeaderValue::from_static("nixcache-oci"));
        if !self.token.as_str().is_empty()
            && let Ok(val) = HeaderValue::from_str(&format!("Bearer {}", self.token.as_str()))
        {
            headers.insert("Authorization", val);
        }
        headers
    }

    fn format_url(&self, is_org: bool, endpoint_suffix: &str) -> String {
        let prefix = if is_org { "orgs" } else { "users" };
        let suffix = if endpoint_suffix.is_empty() {
            String::new()
        } else if endpoint_suffix.starts_with('/') || endpoint_suffix.starts_with('?') {
            endpoint_suffix.to_string()
        } else {
            format!("/{}", endpoint_suffix)
        };
        let base = "https://api.github.com";
        #[cfg(feature = "test-ghcr")]
        let base = self.test_api.as_deref().unwrap_or(base);
        format!(
            "{base}/{}/{}/packages/container/{}{}",
            prefix, self.owner, self.package_name, suffix
        )
    }

    // 远端响应正文可能含令牌、访问路径等私有信息。只保留本地操作名和 HTTP 状态。
    fn handle_status_error(&self, op: Operation, status: StatusCode) -> OciError {
        let target = format!("{}/{}", self.owner, self.package_name);
        let (action, write) = match op {
            Operation::Read => ("read package", false),
            Operation::List => ("list package versions", false),
            Operation::DeleteVersion => ("delete package version", true),
            Operation::DeletePackage => ("delete package", true),
        };
        if status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED {
            let (required_scope, permission) = if write {
                ("delete:packages", "packages: write")
            } else {
                ("read:packages", "packages: read")
            };
            OciError::InsufficientPermission {
                target,
                required_scope,
                details: format!(
                    "GHCR {action} 返回 HTTP {status}。请核对 PAT 的 {required_scope} 或 GitHub Actions 的 {permission} 权限。"
                ),
            }
        } else {
            OciError::DeletionFailed {
                target,
                status,
                details: format!("HTTP {status} during {action}"),
            }
        }
    }

    /// 单页读取供存储盘点核对首尾一致性。404 与成功返回的空列表分开处理。
    pub async fn version_page(
        &self,
        page: usize,
    ) -> Result<Option<Vec<GitHubPackageVersion>>, OciError> {
        let kind = self.owner_type.load(Ordering::Relaxed);
        let mut org = kind != 2;
        loop {
            let url = self.format_url(org, &format!("/versions?per_page=100&page={page}"));
            let (status, _, body) = self
                .transport
                .get(&url, self.get_headers(), MAX_GITHUB_API_RESPONSE_BYTES)
                .await?;
            if status.is_success() {
                self.owner_type
                    .store(if org { 1 } else { 2 }, Ordering::Relaxed);
                return Ok(Some(from_slice(&body)?));
            }
            if status != StatusCode::NOT_FOUND {
                return Err(self.handle_status_error(Operation::List, status));
            }
            if !org || kind != 0 {
                return Ok(None);
            }
            org = false;
        }
    }

    /// 维护任务不能用首页 404、缺页或分页重复证明某个版本已不存在。
    pub async fn verified_versions(&self) -> Result<Vec<GitHubPackageVersion>, OciError> {
        let package = self
            .package()
            .await?
            .filter(|p| p.visibility == Visibility::Private)
            .ok_or(OciError::PackageUnverified)?;
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        let mut tags = HashSet::new();
        let mut digests = HashSet::new();
        for page in 1.. {
            let rows = self
                .version_page(page)
                .await?
                .ok_or(OciError::PackageUnverified)?;
            // 与 version_page 请求的每页 100 条一致。
            let done = rows.len() < 100;
            for row in rows {
                let names = row
                    .metadata
                    .as_ref()
                    .and_then(|m| m.container.as_ref())
                    .and_then(|c| c.tags.as_ref())
                    .ok_or(OciError::PackageUnverified)?;
                if row.id == 0
                    || !seen.insert(row.id)
                    || row.name.is_empty()
                    || !digests.insert(row.name.clone())
                    || names
                        .iter()
                        .any(|name| name.is_empty() || !tags.insert(name.clone()))
                {
                    return Err(OciError::PackageUnverified);
                }
                all.push(row);
            }
            if done {
                break;
            }
        }
        if all.len() != package.version_count || self.package().await?.as_ref() != Some(&package) {
            return Err(OciError::PackageUnverified);
        }
        Ok(all)
    }

    pub async fn list_package_versions(&self) -> Result<Vec<GitHubPackageVersion>, OciError> {
        let mut all = Vec::new();
        for page in 1.. {
            match self.version_page(page).await? {
                Some(items) => {
                    let last = items.len() < 100;
                    all.extend(items);
                    if last {
                        break;
                    }
                }
                None if page == 1 => break,
                None => {
                    return Err(OciError::DeletionDiscoveryFailed {
                        stage: "ghcr_versions",
                        target: self.package_name.clone(),
                        details: "GHCR returned 404 after a partial version listing".to_owned(),
                    });
                }
            }
        }
        Ok(all)
    }

    /// 根据 Tag 查询对应的 Package Version ID
    pub async fn find_version_id_by_tag(&self, tag: &str) -> Result<Option<u64>, OciError> {
        let versions = self.list_package_versions().await?;
        for v in versions {
            if let Some(ref meta) = v.metadata
                && let Some(ref container) = meta.container
                && container.tags.iter().flatten().any(|t| t == tag)
            {
                return Ok(Some(v.id));
            }
        }
        Ok(None)
    }

    /// 删除指定 Version ID 的包版本 (同步移除关联的 Tag)
    pub async fn delete_package_version(&self, version_id: u64) -> Result<(), OciError> {
        self.delete_package_version_status(version_id)
            .await
            .map(|_| ())
    }

    /// 删除前按 ID 再核对摘要、创建时间及全部标签，只接受已核实的包归属。
    pub async fn delete_verified_version(
        &self,
        expected: &GitHubPackageVersion,
    ) -> Result<bool, OciError> {
        let org = match self.owner_type.load(Ordering::Relaxed) {
            1 => true,
            2 => false,
            _ => return Err(OciError::PackageUnverified),
        };
        let target = self.format_url(org, &format!("/versions/{}", expected.id));
        let (status, _, raw) = self
            .transport
            .get(&target, self.get_headers(), MAX_GITHUB_API_RESPONSE_BYTES)
            .await?;
        if !status.is_success() || &from_slice::<GitHubPackageVersion>(&raw)? != expected {
            return Err(OciError::PackageUnverified);
        }
        Ok(self.delete_package_version_status(expected.id).await? != StatusCode::NOT_FOUND)
    }

    /// 保留 404，区分本次删除请求成功与此前或并发删除导致的已不存在。
    pub(crate) async fn delete_package_version_status(
        &self,
        version_id: u64,
    ) -> Result<StatusCode, OciError> {
        let url_suffix = format!("/versions/{}", version_id);
        let cached_type = self.owner_type.load(Ordering::Relaxed);
        let is_org = cached_type != 2;

        let url = self.format_url(is_org, &url_suffix);
        let headers = self.get_headers();
        let status = self.transport.delete(&url, headers).await?;

        if status == StatusCode::NO_CONTENT
            || status == StatusCode::OK
            || status == StatusCode::ACCEPTED
        {
            if cached_type == 0 {
                self.owner_type
                    .store(if is_org { 1 } else { 2 }, Ordering::Relaxed);
            }
            info!(
                "Successfully deleted GHCR package version {} for {}",
                version_id, self.package_name
            );
            Ok(status)
        } else if status == StatusCode::NOT_FOUND && cached_type == 0 && is_org {
            // 尝试用户路由
            let user_url = self.format_url(false, &url_suffix);
            let user_headers = self.get_headers();
            let user_status = self.transport.delete(&user_url, user_headers).await?;
            if user_status == StatusCode::NO_CONTENT
                || user_status == StatusCode::OK
                || user_status == StatusCode::ACCEPTED
                || user_status == StatusCode::NOT_FOUND
            {
                self.owner_type.store(2, Ordering::Relaxed);
                Ok(user_status)
            } else {
                Err(self.handle_status_error(Operation::DeleteVersion, user_status))
            }
        } else if status == StatusCode::NOT_FOUND {
            // 404 仍为幂等成功，但不能把它计为本次实际删除。
            Ok(status)
        } else {
            Err(self.handle_status_error(Operation::DeleteVersion, status))
        }
    }

    /// 根据 Tag 精确删除包版本 (若 Tag 不存在返回 Ok(()))
    pub async fn delete_by_tag(&self, tag: &str) -> Result<(), OciError> {
        match self.find_version_id_by_tag(tag).await? {
            Some(version_id) => self.delete_package_version(version_id).await,
            None => {
                debug!(
                    "GHCR Tag '{}' not found in package {}, skipping deletion",
                    tag, self.package_name
                );
                Ok(())
            }
        }
    }

    /// 整包删除只接受刚核实过的归属路由，不能在删除失败后改试另一归属。
    pub(crate) async fn delete_entire_package(&self) -> Result<(), OciError> {
        let org = match self.owner_type.load(Ordering::Relaxed) {
            1 => true,
            2 => false,
            _ => return Err(OciError::PackageUnverified),
        };
        let status = self
            .transport
            .delete(&self.format_url(org, ""), self.get_headers())
            .await?;
        if matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::OK | StatusCode::ACCEPTED
        ) {
            Ok(())
        } else {
            Err(self.handle_status_error(Operation::DeletePackage, status))
        }
    }
}
