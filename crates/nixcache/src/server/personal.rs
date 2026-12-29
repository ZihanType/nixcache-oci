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
use nixcache_ghcr::{
    OciClient, RegistryCredentials, ReqwestTransport, create_tokio_reqwest_client,
};
use ring::rand::{SecureRandom, SystemRandom};
use rpassword::prompt_password;
use tempfile::NamedTempFile;
use tokio::time::sleep;
use zeroize::Zeroizing;

use super::{
    LiveIndex, ProxyError, ProxyIndexError,
    error::{Failures, SessionError},
    partial,
};
use crate::{credentials, init::check_private_package, inputs::Inputs, options::OciTargetArgs};

const GHCR: &str = "org.nixos.nixcache.ghcr";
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
    Status {
        #[command(flatten)]
        target: OciTargetArgs,
        /// 仅在可保证无交互时读取系统凭据，授权失败立即退出
        #[arg(long)]
        non_interactive: bool,
    },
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
        .ok_or(ProxyError::Home)?;
    let index = home.join(".cache/nixcache-proxy").join(repo);
    partial::private(
        &index,
        home.metadata()
            .map_err(|error| ProxyError::Directory(error.into()))?
            .uid(),
    )
    .map_err(ProxyError::Directory)?;
    Ok(index)
}

pub fn clean(args: CacheArgs) -> Result<(), ProxyError> {
    let Cache::Clean(target) = args.command;
    let (repo, _) = target.resolve()?;
    let (removed, busy) = partial::clear(&directory(&repo)?).map_err(ProxyError::Clear)?;
    eprintln!("已清理 {removed} 个未完成归档，跳过 {busy} 个正在下载的归档");
    Ok(())
}

pub(super) fn stored(repo: &str, non_interactive: bool) -> Result<Secrets, ProxyError> {
    let bytes = if non_interactive {
        credentials::load_silently(GHCR, repo).map_err(ProxyError::NonInteractive)?
    } else {
        credentials::load(GHCR, repo).map_err(ProxyError::Credentials)?
    };
    let value = str::from_utf8(&bytes)?.trim();
    Secrets {
        pat: Zeroizing::new(value.to_owned()),
    }
    .validate()
}

pub(super) struct Secrets {
    pat: Zeroizing<String>,
}

impl Secrets {
    fn validate(self) -> Result<Self, ProxyError> {
        if self.pat.is_empty()
            || self.pat.starts_with("nco1_")
            || self.pat.contains(char::is_whitespace)
        {
            return Err(ProxyError::Token);
        }
        Ok(self)
    }

    pub(super) fn credentials(&self) -> RegistryCredentials {
        RegistryCredentials::new(self.pat.as_str())
    }
}

pub(super) async fn check_package(
    oci: &OciClient<ReqwestTransport>,
) -> Result<(), ProxyIndexError> {
    check_private_package(oci)
        .await
        .map_err(|error| match ProxyIndexError::from_project(&error) {
            ProxyIndexError::Integrity => ProxyIndexError::Integrity,
            ProxyIndexError::Isolated | ProxyIndexError::Archive | ProxyIndexError::Unavailable => {
                ProxyIndexError::Archive
            }
        })
}

pub(super) fn from_pipe() -> Result<Secrets, ProxyError> {
    if io::stdin().is_terminal() {
        return Err(ProxyError::Terminal);
    }
    let mut line = Zeroizing::new(String::new());
    io::stdin()
        .read_line(&mut line)
        .map_err(ProxyError::ReadSecret)?;
    Secrets {
        pat: Zeroizing::new(line.trim().to_owned()),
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
fn logout_result(
    results: impl IntoIterator<Item = Result<(), ProxyError>>,
) -> Result<(), ProxyError> {
    Failures::check(results.into_iter().filter_map(Result::err).collect())
        .map_err(|error| ProxyError::Logout(Box::new(error)))
}

async fn clear_after_logout(index: &Path) -> Result<(), ProxyError> {
    // 先使会话失效，最多等待两秒，让代理释放正在下载的归档锁。
    for _ in 0..10 {
        if partial::clear(index).map_err(ProxyError::Clear)?.1 == 0 {
            return Ok(());
        }
        sleep(Duration::from_millis(200)).await;
    }
    let (_, busy) = partial::clear(index).map_err(ProxyError::Clear)?;
    if busy == 0 {
        Ok(())
    } else {
        Err(ProxyError::Busy(busy))
    }
}

pub async fn authenticate(args: AuthArgs, ctx: &Inputs) -> Result<(), ProxyError> {
    let (target, non_interactive) = match &args.command {
        Auth::Login(t) | Auth::Logout(t) => (t, false),
        Auth::Status {
            target,
            non_interactive,
        } => (target, *non_interactive),
    };
    let (repo, registry) = target.resolve()?;
    if matches!(args.command, Auth::Logout(_)) {
        let deleted = credentials::delete(GHCR, &repo).map_err(ProxyError::DeleteSecret);
        let index = match directory(&repo) {
            Ok(index) => index,
            Err(error) => return logout_result([deleted, Err(error)]),
        };
        let revoked = invalidate(&index).map_err(ProxyError::Revoke);
        let cleared = clear_after_logout(&index).await;
        logout_result([deleted, revoked, cleared])?;
        eprintln!("已注销本机读取凭据并清理残片，未撤销远端 GitHub PAT");
        return Ok(());
    }
    let index_dir = directory(&repo)?;
    let login = matches!(args.command, Auth::Login(_));
    let key = ctx.public_key()?.to_owned();
    let secrets = if login {
        Secrets {
            pat: Zeroizing::new(
                prompt_password("请输入本机 GHCR 只读 PAT：").map_err(ProxyError::ReadSecret)?,
            ),
        }
        .validate()?
    } else {
        stored(&repo, non_interactive)?
    };
    let oci = create_tokio_reqwest_client(
        &registry,
        &repo,
        secrets.credentials(),
        false,
        ctx.transport(),
    )?;
    LiveIndex::open(oci, key, None).await?;
    if login {
        credentials::save(GHCR, &repo, secrets.pat.as_bytes()).map_err(ProxyError::Credentials)?;
        if stored(&repo, false)?.pat != secrets.pat {
            return Err(ProxyError::ReadBack);
        }
        invalidate(&index_dir).map_err(ProxyError::Revoke)?;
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
    pub(super) fn open(index: &Path, port: u16) -> Result<Self, SessionError> {
        // 每次监听成功后生成独立的 256 位口令，防止旧端口的口令被复用。
        let mut secret = [0; 32];
        SystemRandom::new().fill(&mut secret)?;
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
        let message = logout_result([
            Err(ProxyError::DeleteSecret(credentials::CredentialError::Io(
                io::ErrorKind::PermissionDenied.into(),
            ))),
            Err(ProxyError::Revoke(io::ErrorKind::PermissionDenied.into())),
            Err(ProxyError::Clear(
                io::Error::from(io::ErrorKind::PermissionDenied).into(),
            )),
        ])
        .unwrap_err()
        .to_string();
        for text in ["auth logout", "系统凭据", "会话撤销失败", "残片清理失败"] {
            assert!(message.contains(text));
        }
        assert!(logout_result([Ok(()), Ok(()), Ok(())]).is_ok());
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
