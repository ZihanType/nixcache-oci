//! 系统凭据只交给当前用户的代理。Nix 使用独立的短期本地口令。
use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    str,
    time::Duration,
};

use axum::{
    Router,
    extract::Request,
    http::{
        StatusCode,
        header::{AUTHORIZATION, WWW_AUTHENTICATE},
    },
    middleware::{self, Next},
    response::IntoResponse,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use clap::{Args, Subcommand};
use nixcache_core::metadata::device_verifier;
use nixcache_ghcr::{
    OciClient, RegistryCredentials, ReqwestTransport, create_tokio_reqwest_client,
};
use ring::rand::{SecureRandom, SystemRandom};
use rpassword::prompt_password;
use tempfile::NamedTempFile;
use tokio::time::sleep;
use zeroize::Zeroizing;

use super::{LiveIndex, ProxyError, ProxyIndexError, partial};
use crate::{credentials, env::Env, metadata::ReadClient, options::OciTargetArgs};

const GHCR: &str = "org.nixos.nixcache.ghcr";
const METADATA: &str = "org.nixos.nixcache.metadata";
const LOCKED: ProxyError =
    ProxyError::Personal("读取凭据不可用，请解锁系统凭据库或运行 nixcache auth login");

#[derive(Args, Debug)]
pub struct AuthArgs {
    #[command(subcommand)]
    command: Auth,
}

#[derive(Subcommand, Debug)]
enum Auth {
    /// 隐藏输入，只在远端验证成功后保存
    Login(OciTargetArgs),
    /// 用本机凭据强制读取远端生产索引
    Status(OciTargetArgs),
    /// 删除本地读取权限和未完成的归档
    Logout(OciTargetArgs),
}

#[derive(Args, Debug)]
pub struct CacheArgs {
    #[command(subcommand)]
    command: Cache,
}

#[derive(Subcommand, Debug)]
enum Cache {
    /// 清理该仓库各分段目录中的闲置残片
    Clean(OciTargetArgs),
}

pub(super) fn directory(repo: &str) -> Result<PathBuf, ProxyError> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or(LOCKED)?;
    let index = home.join(".cache/nixcache-proxy").join(repo);
    partial::private(&index, home.metadata().map_err(|_| LOCKED)?.uid()).map_err(|_| LOCKED)?;
    Ok(index)
}

pub fn clean(args: CacheArgs) -> Result<(), ProxyError> {
    let Cache::Clean(target) = args.command;
    let (repo, _) = target.resolve()?;
    let (removed, busy) =
        partial::clear(&directory(&repo)?).map_err(|_| ProxyError::Personal("清理分段目录失败"))?;
    eprintln!("已清理 {removed} 个未完成归档，跳过 {busy} 个正在下载的归档");
    Ok(())
}

pub(super) fn reader(repo: &str) -> Result<ReadClient, ProxyError> {
    let token = stored(METADATA, repo)?;
    if device_verifier(&token).is_none() {
        return Err(LOCKED);
    }
    ReadClient::device(repo, token).map_err(|error| ProxyIndexError::Metadata(error).into())
}

fn stored(service: &str, repo: &str) -> Result<Zeroizing<String>, ProxyError> {
    let bytes = credentials::load(service, repo).map_err(|_| LOCKED)?;
    let value = str::from_utf8(&bytes).map_err(|_| LOCKED)?.trim();
    // 配置切换不能把原设备令牌带给另一个服务。注销仍按仓库名清理旧凭据。
    let token = if service == METADATA {
        let (origin, token) = value.split_once('\n').ok_or(LOCKED)?;
        if origin != worker_address()? {
            return Err(ProxyError::Personal(
                "元数据服务地址已变更，请核实后重新登录",
            ));
        }
        token
    } else {
        value
    };
    Ok(Zeroizing::new(token.to_owned()))
}

fn worker_address() -> Result<String, ProxyError> {
    let address = Env::get("NIXCACHE_METADATA_URL").ok_or(LOCKED)?;
    Ok(address.trim_end_matches('/').to_owned())
}

pub(super) struct Secrets {
    worker: Zeroizing<String>,
    pat: Zeroizing<String>,
}

impl Secrets {
    fn validate(self) -> Result<Self, ProxyError> {
        if device_verifier(&self.worker).is_none() {
            return Err(ProxyError::Personal("元数据读取令牌格式无效"));
        }
        if self.pat.is_empty()
            || self.pat.starts_with("nco1_")
            || self.pat.contains(char::is_whitespace)
        {
            return Err(ProxyError::Personal("GHCR 只读令牌格式无效"));
        }
        Ok(self)
    }

    pub(super) fn credentials(&self) -> RegistryCredentials {
        RegistryCredentials::new(self.pat.as_str())
    }

    pub(super) async fn open(
        &self,
        repo: &str,
        key: String,
        oci: &OciClient<ReqwestTransport>,
    ) -> Result<LiveIndex, ProxyError> {
        let client =
            ReadClient::device(repo, self.worker.clone()).map_err(ProxyIndexError::Metadata)?;
        let index = LiveIndex::open(client, key).await?;
        check_package(oci).await?;
        Ok(index)
    }
}

pub(super) async fn check_package(
    oci: &OciClient<ReqwestTransport>,
) -> Result<(), ProxyIndexError> {
    match oci.manifests().has_initial_marker().await {
        Ok(true) => Ok(()),
        Err(error)
            if matches!(
                ProxyIndexError::from_read(&error),
                ProxyIndexError::Integrity
            ) =>
        {
            Err(ProxyIndexError::Integrity)
        }
        _ => Err(ProxyIndexError::Archive),
    }
}

pub(super) fn read(repo: &str, pipe: bool) -> Result<Secrets, ProxyError> {
    let input = |service: &str| {
        if !pipe {
            return stored(service, repo);
        }
        if io::stdin().is_terminal() {
            return Err(ProxyError::Personal("临时令牌必须通过管道输入"));
        }
        let mut line = Zeroizing::new(String::new());
        io::stdin().read_line(&mut line).map_err(|_| LOCKED)?;
        Ok(Zeroizing::new(line.trim().to_owned()))
    };
    Secrets {
        worker: input(METADATA)?,
        pat: input(GHCR)?,
    }
    .validate()
}

fn invalidate(index: &Path) -> io::Result<()> {
    for entry in fs::read_dir(index)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("local-") && name.ends_with(".netrc") {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

// 注销的三个步骤都要执行。残片锁或目录错误不能掩盖凭据仍然有效的风险。
fn logout_result(deleted: bool, revoked: bool, cleared: bool) -> Result<(), ProxyError> {
    let mut errors = Vec::new();
    if !deleted {
        errors.push("系统凭据未能删除，请检查凭据库");
    }
    if !revoked {
        errors.push("本地代理会话撤销失败");
    }
    if !cleared {
        errors.push("残片清理失败或仍在使用");
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ProxyError::Logout(errors.join("。")))
    }
}

async fn clear_after_logout(index: &Path) -> bool {
    // 先使会话失效，最多等待两秒，让代理释放正在下载的归档锁。
    for _ in 0..10 {
        match partial::clear(index) {
            Ok((_, 0)) => return true,
            Err(_) => return false,
            _ => sleep(Duration::from_millis(200)).await,
        }
    }
    false
}

pub async fn authenticate(args: AuthArgs) -> Result<(), ProxyError> {
    let target = match &args.command {
        Auth::Login(t) | Auth::Status(t) | Auth::Logout(t) => t,
    };
    let (repo, registry) = target.resolve()?;
    if matches!(args.command, Auth::Logout(_)) {
        let worker = credentials::delete(METADATA, &repo);
        let pat = credentials::delete(GHCR, &repo);
        let deleted = worker.is_ok() && pat.is_ok();
        let Ok(index) = directory(&repo) else {
            return logout_result(deleted, false, false);
        };
        let revoked = invalidate(&index).is_ok();
        let cleared = clear_after_logout(&index).await;
        logout_result(deleted, revoked, cleared)?;
        eprintln!("已注销本机读取凭据并清理残片，未撤销远端设备授权和 GitHub PAT");
        return Ok(());
    }
    let index_dir = directory(&repo)?;
    let login = matches!(args.command, Auth::Login(_));
    let key = Env::get("NIXCACHE_PUBLIC_KEY").ok_or(ProxyError::Personal("缺少缓存签名公钥"))?;
    let secrets = if login {
        Secrets {
            worker: Zeroizing::new(
                prompt_password("请输入本机 Worker 只读令牌：").map_err(|_| LOCKED)?,
            ),
            pat: Zeroizing::new(prompt_password("请输入本机 GHCR 只读 PAT：").map_err(|_| LOCKED)?),
        }
        .validate()?
    } else {
        read(&repo, false)?
    };
    let oci = create_tokio_reqwest_client(
        &registry,
        &repo,
        secrets.credentials(),
        false,
        Default::default(),
    )?;
    secrets.open(&repo, key, &oci).await?;
    if login {
        for (service, token) in [(METADATA, secrets.worker), (GHCR, secrets.pat)] {
            let value = if service == METADATA {
                Zeroizing::new(format!("{}\n{}", worker_address()?, token.as_str()))
            } else {
                token.clone()
            };
            credentials::save(service, &repo, value.as_bytes()).map_err(|_| LOCKED)?;
            if stored(service, &repo)? != token {
                return Err(LOCKED);
            }
        }
        invalidate(&index_dir).map_err(|_| ProxyError::Personal("旧代理会话撤销失败"))?;
    }
    eprintln!("{repo} 的元数据和 GHCR 归档均可读");
    Ok(())
}

pub(super) struct Session {
    path: PathBuf,
    header: String,
    ino: u64,
}

impl Session {
    pub(super) fn open(index: &Path, port: u16) -> io::Result<Self> {
        // 每次监听成功后生成独立的 256 位口令，防止旧端口的口令被复用。
        let mut secret = [0; 32];
        SystemRandom::new()
            .fill(&mut secret)
            .map_err(|_| io::Error::other("无法生成本地口令"))?;
        let password = URL_SAFE_NO_PAD.encode(secret);
        let path = index.join(format!("local-{port}.netrc"));
        let mut tmp = NamedTempFile::new_in(index)?;
        writeln!(tmp, "machine 127.0.0.1 login nixcache password {password}")?;
        let ino = tmp.persist(&path)?.metadata()?.ino();
        let header = format!("Basic {}", STANDARD.encode(format!("nixcache:{password}")));
        Ok(Self { path, header, ino })
    }

    pub(super) fn protect(&self, router: Router) -> Router {
        let header = self.header.clone();
        let path = self.path.clone();
        let ino = self.ino;
        router.layer(middleware::from_fn(move |request: Request, next: Next| {
            let valid = request
                .headers()
                .get(AUTHORIZATION)
                .is_some_and(|v| v.as_bytes() == header.as_bytes())
                && path.metadata().is_ok_and(|meta| meta.ino() == ino);
            async move {
                if valid {
                    next.run(request).await
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        [(WWW_AUTHENTICATE, "Basic realm=\"nixcache\"")],
                    )
                        .into_response()
                }
            }
        }))
    }

    pub(super) async fn revoked(&self) {
        while self
            .path
            .metadata()
            .is_ok_and(|meta| meta.ino() == self.ino)
        {
            // 注销后及时中止尚在传输的响应。
            sleep(Duration::from_millis(200)).await;
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self
            .path
            .metadata()
            .is_ok_and(|meta| meta.ino() == self.ino)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, routing::get};
    use tempfile::tempdir;
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn logout_reports_every_failure() {
        let message = logout_result(false, false, false).unwrap_err().to_string();
        for text in ["auth logout", "系统凭据", "会话撤销失败", "残片清理失败"] {
            assert!(message.contains(text));
        }
        assert!(logout_result(true, true, true).is_ok());
    }

    #[tokio::test]
    async fn local_authentication_expires_and_never_uses_pat() {
        let dir = tempdir().unwrap();
        let session = Session::open(dir.path(), 37515).unwrap();
        assert_eq!(session.path.metadata().unwrap().mode() & 0o777, 0o600);
        let router = session.protect(Router::new().route("/_status", get(|| async { "ok" })));
        let query = |value: &str| {
            router.clone().oneshot(
                Request::builder()
                    .uri("/_status")
                    .header(AUTHORIZATION, value)
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(query("Basic invalid").await.unwrap().status(), 401);
        assert_eq!(query(&session.header).await.unwrap().status(), 200);
        invalidate(dir.path()).unwrap();
        assert_eq!(query(&session.header).await.unwrap().status(), 401);
        session.revoked().await;
    }
}
