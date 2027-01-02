use std::{
    collections::HashSet,
    fmt,
    num::{NonZeroU64, TryFromIntError},
    slice::from_ref,
    sync::OnceLock,
};

use error2::prelude::*;
use http::{HeaderMap, HeaderValue, StatusCode, header::InvalidHeaderValue};
use nixcache_core::{
    NarDigest, Repository, error::core_error, json::from_slice, runtime_debug, timestamp,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use time::UtcDateTime;

use crate::{
    ContentDigest, OciTag, RegistryCredentials,
    auth::bearer_header,
    error::{OciError, oci_error},
    transport::OciTransport,
};

const MAX_GITHUB_API_RESPONSE_BYTES: u64 = 4 << 20;

pub const GHCR_HOST: &str = "ghcr.io";
pub(crate) const PACKAGE_SUFFIX: &str = "nix-cache";

// GitHub Packages 每页最多 100 行，满页必须再取一页才能证明枚举完整。
pub(crate) const PAGE_SIZE: usize = 100;

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum PackageError {
    #[error2(display("GitHub Packages 令牌不是合法的 HTTP 认证头"))]
    Token {
        source: InvalidHeaderValue,
        backtrace: Backtrace,
    },
    #[error2(display("缓存包名称与目标不符"))]
    Name { backtrace: Backtrace },
    #[error2(display("缓存包归属与目标不符"))]
    Owner { backtrace: Backtrace },
    #[error2(display("缓存包不是可核实的私有包"))]
    Private { backtrace: Backtrace },
    #[error2(display("无法核实缓存包归属路由"))]
    Route { backtrace: Backtrace },
    #[error2(display("缺少版本列表第 {value} 页"))]
    MissingPage { value: usize, backtrace: Backtrace },
    #[error2(display("版本列表重复出现版本 {id}"))]
    DuplicateId { id: VersionId, backtrace: Backtrace },
    #[error2(display("版本列表重复出现摘要 {digest}"))]
    DuplicateDigest {
        digest: NarDigest,
        backtrace: Backtrace,
    },
    #[error2(display("版本 {id} 的标签为空或重复"))]
    Tags { id: VersionId, backtrace: Backtrace },
    #[error2(display("版本 {id} 的创建时间无效"))]
    CreatedAt { id: VersionId, backtrace: Backtrace },
    #[error2(display("应有 {expected} 个版本，实际读取 {actual} 个"))]
    Count {
        expected: usize,
        actual: usize,
        backtrace: Backtrace,
    },
    #[error2(display("枚举期间缓存包发生变化"))]
    Changed { backtrace: Backtrace },
    #[error2(display("版本 {id} 与删除前的记录不符"))]
    VersionChanged { id: VersionId, backtrace: Backtrace },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Read,
    List { page: usize },
    CheckVersion(VersionId),
    DeleteVersion(VersionId),
    DeletePackage,
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read => f.write_str("读取缓存包"),
            Self::List { page } => write!(f, "列出第 {page} 页版本"),
            Self::CheckVersion(id) => write!(f, "复核版本 {id}"),
            Self::DeleteVersion(id) => write!(f, "删除版本 {id}"),
            Self::DeletePackage => f.write_str("删除整个包"),
        }
    }
}

/// GitHub 的响应正文可能含私有信息，只保留本地操作身份和实际 HTTP 状态。
#[derive(Debug, Error2)]
pub struct PackageRequestError {
    backtrace: Backtrace,
    target: String,
    operation: Operation,
    status: StatusCode,
}

impl PackageRequestError {
    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn operation(&self) -> Operation {
        self.operation
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn permission_denied(&self) -> bool {
        matches!(
            self.status,
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED
        )
    }
}

impl fmt::Display for PackageRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GHCR {}（{}）收到 HTTP {}",
            self.operation, self.target, self.status
        )?;
        if self.permission_denied() {
            let (scope, permission) = match self.operation {
                Operation::Read | Operation::List { .. } | Operation::CheckVersion(_) => {
                    ("read:packages", "packages: read")
                }
                Operation::DeleteVersion(_) | Operation::DeletePackage => {
                    ("delete:packages", "packages: write")
                }
            };
            write!(
                f,
                "。请核对 PAT 的 {scope} 或 GitHub Actions 的 {permission} 权限"
            )?;
        }
        Ok(())
    }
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

impl fmt::Display for Visibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
enum OwnerKind {
    Organization,
    User,
}

impl OwnerKind {
    fn route(self) -> &'static str {
        match self {
            Self::Organization => "orgs",
            Self::User => "users",
        }
    }
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum PackageType {
    Container,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct PackageId(NonZeroU64);

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
struct OwnerId(NonZeroU64);

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[must_use]
pub struct VersionId(NonZeroU64);

impl TryFrom<u64> for VersionId {
    type Error = TryFromIntError;

    fn try_from(raw: u64) -> Result<Self, Self::Error> {
        NonZeroU64::try_from(raw).map(Self)
    }
}

impl fmt::Display for VersionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct PackageOwner {
    id: OwnerId,
    login: String,
    #[serde(rename = "type")]
    kind: OwnerKind,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Package {
    pub(crate) id: PackageId,
    name: String,
    package_type: PackageType,
    pub(crate) owner: PackageOwner,
    pub(crate) visibility: Visibility,
    pub(crate) version_count: usize,
}

/// 输入始终是仓库名，缓存包路径由客户端追加。
pub fn canonical_repository(repo: &str) -> Result<Repository, OciError> {
    Repository::parse(repo).map_err(|_| oci_error::InvalidRepository2.build())
}

// 盘点只读取摘要，删除预览只需要版本编号和标签。任何一种都不能直接用于回收。
#[derive(Deserialize)]
struct DigestRow {
    name: ContentDigest,
}

#[derive(Deserialize)]
struct Container {
    tags: Vec<OciTag>,
}

#[derive(Deserialize)]
struct Metadata {
    container: Container,
}

#[derive(Deserialize)]
struct TaggedRow {
    id: VersionId,
    metadata: Metadata,
}

#[derive(Deserialize)]
struct VersionRow {
    name: ContentDigest,
    id: VersionId,
    created_at: Option<String>,
    metadata: Metadata,
}

/// 经私有包归属、版本数量及标签唯一性校验的版本。只能由完整枚举产生。
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct GitHubPackageVersion(VersionFacts);

/// 单行只能说明该版本的当前内容，不能证明整包归属、数量或唯一性。
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
struct VersionFacts {
    id: VersionId,
    digest: NarDigest,
    created_at: Option<UtcDateTime>,
    tags: Vec<OciTag>,
}

impl GitHubPackageVersion {
    pub fn id(&self) -> VersionId {
        self.0.id
    }

    pub fn digest(&self) -> &NarDigest {
        &self.0.digest
    }

    /// `None` 表示版本记录未提供创建时间，缺少时间时不能据此判定可删除。
    pub fn created_at(&self) -> Option<UtcDateTime> {
        self.0.created_at
    }

    pub fn tags(&self) -> &[OciTag] {
        &self.0.tags
    }
}

impl VersionRow {
    fn into_facts(self) -> Result<VersionFacts, OciError> {
        let created_at = self
            .created_at
            .map(|raw| timestamp::parse(&raw).context(package_error::CreatedAt2 { id: self.id }))
            .transpose()
            .context(oci_error::PackageUnverified2)?;
        Ok(VersionFacts {
            id: self.id,
            digest: NarDigest::parse(self.name.as_str())
                .context(core_error::Type2)
                .context(oci_error::Core2)?,
            created_at,
            tags: self.metadata.container.tags,
        })
    }
}

/// GitHub Packages REST API 专用客户端 (处理 GHCR 上的包版本与 Tag 物理删除)
pub struct GitHubPackagesClient<T: OciTransport> {
    transport: T,
    authorization: Option<HeaderValue>,
    owner: String,
    package_name: String,
    owner_type: OnceLock<OwnerKind>,
    #[cfg(feature = "test-ghcr")]
    test_api: Option<String>,
}

impl<T: OciTransport + Clone> Clone for GitHubPackagesClient<T> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            authorization: self.authorization.clone(),
            owner: self.owner.clone(),
            package_name: self.package_name.clone(),
            owner_type: self.owner_type.clone(),
            #[cfg(feature = "test-ghcr")]
            test_api: self.test_api.clone(),
        }
    }
}

#[must_use]
pub(crate) struct ProbeVersion<'a, T: OciTransport> {
    client: &'a GitHubPackagesClient<T>,
    version: GitHubPackageVersion,
    digest: ContentDigest,
    tag: OciTag,
}
#[must_use]
pub(crate) struct DeletedProbe<'a, T: OciTransport>(ProbeVersion<'a, T>);

impl<'a, T: OciTransport> ProbeVersion<'a, T> {
    pub(crate) async fn delete(self) -> Result<DeletedProbe<'a, T>, OciError> {
        let id = self.version.id();
        if !self
            .client
            .delete_verified_version(&self.version)
            .await
            .attach()?
        {
            return Err(self
                .client
                .handle_status_error(Operation::DeleteVersion(id), StatusCode::NOT_FOUND));
        }
        Ok(DeletedProbe(self))
    }
}
impl<T: OciTransport> DeletedProbe<'_, T> {
    pub(crate) fn digest(&self) -> &ContentDigest {
        &self.0.digest
    }

    pub(crate) async fn remains(&self) -> Result<bool, OciError> {
        let probe = &self.0;
        Ok(probe
            .client
            .verified_versions()
            .await
            .attach()?
            .iter()
            .any(|item| {
                item.id() == probe.version.id()
                    || ContentDigest::from(item.digest()) == probe.digest
                    || item.tags().contains(&probe.tag)
            }))
    }
}

impl<T: OciTransport> GitHubPackagesClient<T> {
    /// 构造 GitHubPackagesClient 实例
    pub(crate) fn new(
        transport: T,
        credentials: &RegistryCredentials,
        repo: &Repository,
    ) -> Result<Self, OciError> {
        let (owner, name) = repo.split_once('/').expect("validated owner/repo");
        Ok(Self {
            transport,
            authorization: credentials
                .secret()
                .map(bearer_header)
                .transpose()
                .context(package_error::Token2)
                .context(oci_error::PackageUnverified2)?,
            owner: owner.into(),
            package_name: format!("{name}%2F{PACKAGE_SUFFIX}"),
            owner_type: OnceLock::new(),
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
    pub(crate) async fn private_package(&self) -> Result<Package, OciError> {
        self.package()
            .await
            .attach()?
            .filter(|p| p.visibility == Visibility::Private)
            .context(package_error::Private2)
            .context(oci_error::PackageUnverified2)
    }

    pub async fn visibility(&self) -> Result<Option<Visibility>, OciError> {
        Ok(self
            .package()
            .await
            .attach()?
            .map(|package| package.visibility))
    }

    pub(crate) async fn package(&self) -> Result<Option<Package>, OciError> {
        for org in [OwnerKind::Organization, OwnerKind::User] {
            let (status, _, body) = self
                .transport
                .get(
                    &self.format_url(org, ""),
                    self.get_headers(),
                    MAX_GITHUB_API_RESPONSE_BYTES,
                )
                .await
                .context(oci_error::Transport2)
                .map_err(OciError::classify_limit)?;
            if status == StatusCode::NOT_FOUND {
                continue;
            }
            if !status.is_success() {
                return Err(self.handle_status_error(Operation::Read, status));
            }
            let package: Package = from_slice(&body).context(oci_error::Json2)?;
            if package.name != self.package_name.replace("%2F", "/") {
                return Err(package_error::Name2
                    .build()
                    .context(oci_error::PackageUnverified2));
            }
            if !package.owner.login.eq_ignore_ascii_case(&self.owner) || package.owner.kind != org {
                return Err(package_error::Owner2
                    .build()
                    .context(oci_error::PackageUnverified2));
            }
            self.confirm_route(org)
                .context(oci_error::PackageUnverified2)?;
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
        if let Some(value) = &self.authorization {
            headers.insert("Authorization", value.clone());
        }
        headers
    }

    fn confirm_route(&self, kind: OwnerKind) -> Result<(), PackageError> {
        if *self.owner_type.get_or_init(|| kind) == kind {
            Ok(())
        } else {
            package_error::Route2.fail()
        }
    }

    fn routes(&self) -> &'static [OwnerKind] {
        match self.owner_type.get() {
            Some(OwnerKind::Organization) => &[OwnerKind::Organization],
            Some(OwnerKind::User) => &[OwnerKind::User],
            None => &[OwnerKind::Organization, OwnerKind::User],
        }
    }

    fn format_url(&self, kind: OwnerKind, endpoint_suffix: &str) -> String {
        let prefix = kind.route();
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

    fn handle_status_error(&self, operation: Operation, status: StatusCode) -> OciError {
        PackageRequestError2 {
            target: format!("{}/{}", self.owner, self.package_name),
            operation,
            status,
        }
        .build()
        .context(oci_error::PackageRequest2)
    }

    async fn page<R: DeserializeOwned>(&self, page: usize) -> Result<Option<Vec<R>>, OciError> {
        for &kind in self.routes() {
            let url = self.format_url(kind, &format!("/versions?per_page={PAGE_SIZE}&page={page}"));
            let (status, _, body) = self
                .transport
                .get(&url, self.get_headers(), MAX_GITHUB_API_RESPONSE_BYTES)
                .await
                .context(oci_error::Transport2)
                .map_err(OciError::classify_limit)?;
            if status.is_success() {
                let rows = from_slice(&body).context(oci_error::Json2)?;
                self.confirm_route(kind)
                    .context(oci_error::PackageUnverified2)?;
                return Ok(Some(rows));
            }
            if status != StatusCode::NOT_FOUND {
                return Err(self.handle_status_error(Operation::List { page }, status));
            }
        }
        Ok(None)
    }

    /// 存储盘点核对首尾摘要。404 与成功返回的空列表分开处理。
    pub async fn version_page(&self, page: usize) -> Result<Option<Vec<ContentDigest>>, OciError> {
        Ok(self
            .page::<DigestRow>(page)
            .await
            .attach()?
            .map(|rows| rows.into_iter().map(|r| r.name).collect()))
    }

    pub(crate) async fn tagged_page(
        &self,
        page: usize,
    ) -> Result<Option<Vec<(VersionId, Vec<OciTag>)>>, OciError> {
        let Some(rows) = self.page::<TaggedRow>(page).await.attach()? else {
            return Ok(None);
        };
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let mut tags = row.metadata.container.tags;
            tags.sort();
            if tags.windows(2).any(|pair| pair[0] == pair[1]) {
                return Err(package_error::Tags2 { id: row.id }
                    .build()
                    .context(oci_error::PackageUnverified2));
            }
            result.push((row.id, tags));
        }
        Ok(Some(result))
    }

    /// 维护任务不能用首页 404、缺页或分页重复证明某个版本已不存在。
    pub async fn verified_versions(&self) -> Result<Vec<GitHubPackageVersion>, OciError> {
        let package = self.private_package().await.attach()?;
        let versions = self.all_versions().await.attach()?;
        if versions.len() != package.version_count {
            return Err(package_error::Count2 {
                expected: package.version_count,
                actual: versions.len(),
            }
            .build()
            .context(oci_error::PackageUnverified2));
        }
        if self.package().await.attach()?.as_ref() != Some(&package) {
            return Err(package_error::Changed2
                .build()
                .context(oci_error::PackageUnverified2));
        }
        Ok(versions.into_iter().map(GitHubPackageVersion).collect())
    }

    async fn all_versions(&self) -> Result<Vec<VersionFacts>, OciError> {
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        let mut tags = HashSet::new();
        let mut digests = HashSet::new();
        for page in 1.. {
            let rows = self
                .page::<VersionRow>(page)
                .await
                .attach()?
                .context(package_error::MissingPage2 { value: page })
                .context(oci_error::PackageUnverified2)?;
            let done = rows.len() < PAGE_SIZE;
            for row in rows {
                let row = row.into_facts().attach()?;
                if !seen.insert(row.id) {
                    return Err(package_error::DuplicateId2 { id: row.id }
                        .build()
                        .context(oci_error::PackageUnverified2));
                }
                if !digests.insert(row.digest.clone()) {
                    return Err(package_error::DuplicateDigest2 { digest: row.digest }
                        .build()
                        .context(oci_error::PackageUnverified2));
                }
                if row.tags.iter().any(|name| !tags.insert(name.clone())) {
                    return Err(package_error::Tags2 { id: row.id }
                        .build()
                        .context(oci_error::PackageUnverified2));
                }
                all.push(row);
            }
            if done {
                break;
            }
        }
        Ok(all)
    }

    /// 探测产物的标签和摘要必须唯一匹配；删除后仍须完整枚举，不能把 404 当作已清理。
    pub(crate) async fn probe_version(
        &self,
        digest: ContentDigest,
        tag: OciTag,
    ) -> Result<Option<ProbeVersion<'_, T>>, OciError> {
        Ok(self
            .verified_versions()
            .await
            .attach()?
            .into_iter()
            .find(|item| {
                ContentDigest::from(item.digest()) == digest && item.tags() == from_ref(&tag)
            })
            .map(|version| ProbeVersion {
                client: self,
                version,
                digest,
                tag,
            }))
    }

    pub async fn find_version_id_by_tag(
        &self,
        tag: &OciTag,
    ) -> Result<Option<VersionId>, OciError> {
        let mut result = None;
        let mut seen = HashSet::new();
        for page in 1.. {
            let Some(rows) = self.tagged_page(page).await.attach()? else {
                if page == 1 {
                    return Ok(None);
                }
                return Err(package_error::MissingPage2 { value: page }
                    .build()
                    .context(oci_error::PackageUnverified2));
            };
            let done = rows.len() < PAGE_SIZE;
            for (id, tags) in rows {
                if !seen.insert(id) {
                    return Err(package_error::DuplicateId2 { id }
                        .build()
                        .context(oci_error::PackageUnverified2));
                }
                if tags.iter().any(|t| t == tag) && result.replace(id).is_some() {
                    return Err(package_error::Tags2 { id }
                        .build()
                        .context(oci_error::PackageUnverified2));
                }
            }
            if done {
                break;
            }
        }
        Ok(result)
    }

    // 常规清理允许其他任务已删除。权限探测必须收到本次 DELETE 的成功响应。
    #[cfg(test)]
    pub(crate) async fn delete_package_version(
        &self,
        version_id: VersionId,
    ) -> Result<(), OciError> {
        self.delete_package_version_status(version_id)
            .await
            .attach()
            .map(drop)
    }

    /// 删除前按 ID 再核对摘要、创建时间及全部标签，只接受已核实的包归属。
    pub(crate) async fn delete_verified_version(
        &self,
        expected: &GitHubPackageVersion,
    ) -> Result<bool, OciError> {
        let kind = *self
            .owner_type
            .get()
            .context(package_error::Route2)
            .context(oci_error::PackageUnverified2)?;
        let target = self.format_url(kind, &format!("/versions/{}", expected.id()));
        let (status, _, raw) = self
            .transport
            .get(&target, self.get_headers(), MAX_GITHUB_API_RESPONSE_BYTES)
            .await
            .context(oci_error::Transport2)
            .map_err(OciError::classify_limit)?;
        if !status.is_success() {
            return Err(self.handle_status_error(Operation::CheckVersion(expected.id()), status));
        }
        if from_slice::<VersionRow>(&raw)
            .context(oci_error::Json2)?
            .into_facts()
            .attach()?
            != expected.0
        {
            return Err(package_error::VersionChanged2 { id: expected.id() }
                .build()
                .context(oci_error::PackageUnverified2));
        }
        Ok(self
            .delete_package_version_status(expected.id())
            .await
            .attach()?
            != StatusCode::NOT_FOUND)
    }

    /// 保留 404，区分本次删除成功与此前或并发删除导致的已不存在。
    async fn delete_package_version_status(
        &self,
        version_id: VersionId,
    ) -> Result<StatusCode, OciError> {
        for &kind in self.routes() {
            let url = self.format_url(kind, &format!("/versions/{version_id}"));
            let status = self
                .transport
                .delete(&url, self.get_headers())
                .await
                .context(oci_error::Transport2)
                .map_err(OciError::classify_limit)?;
            match status {
                StatusCode::NO_CONTENT | StatusCode::OK | StatusCode::ACCEPTED => {
                    self.confirm_route(kind)
                        .context(oci_error::PackageUnverified2)?;
                    runtime_debug!("已删除 GHCR 包版本");
                    return Ok(status);
                }
                StatusCode::NOT_FOUND => continue,
                _ => {
                    return Err(
                        self.handle_status_error(Operation::DeleteVersion(version_id), status)
                    );
                }
            }
        }
        Ok(StatusCode::NOT_FOUND)
    }

    /// 根据 Tag 精确删除包版本 (若 Tag 不存在返回 Ok(()))
    #[cfg(test)]
    pub(crate) async fn delete_by_tag(&self, tag: &OciTag) -> Result<(), OciError> {
        match self.find_version_id_by_tag(tag).await.attach()? {
            Some(version_id) => self.delete_package_version(version_id).await.attach(),
            None => {
                runtime_debug!("未找到 GHCR 标签，跳过删除");
                Ok(())
            }
        }
    }

    /// 整包删除只接受刚核实过的归属路由，不能在删除失败后改试另一归属。
    pub(crate) async fn delete_entire_package(&self) -> Result<(), OciError> {
        let org = *self
            .owner_type
            .get()
            .context(package_error::Route2)
            .context(oci_error::PackageUnverified2)?;
        let status = self
            .transport
            .delete(&self.format_url(org, ""), self.get_headers())
            .await
            .context(oci_error::Transport2)
            .map_err(OciError::classify_limit)?;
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
