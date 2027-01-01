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
use error2::prelude::*;
use nixcache_core::{Repository, diagnostic, local_notice};
use nixcache_ghcr::{OciClient, RegistryCredentials, ReqwestTransport, reader};
use ring::rand::{SecureRandom, SystemRandom};
use tempfile::NamedTempFile;
use tokio::time::sleep;
use zeroize::Zeroizing;

use super::{
    LiveIndex, ProxyError, ProxyIndexError,
    error::{Failures, SessionError, partial_error},
    partial,
};
use crate::{
    credentials,
    credentials::credential_error,
    init::check_private_package,
    inputs::Inputs,
    options::OciTargetArgs,
    server::error::{proxy_error, session_error},
    terminal::read_secret,
};

const GHCR: &str = "org.nixos.nixcache.ghcr";
#[derive(Args, Debug)]
pub struct AuthArgs {
    #[command(subcommand)]
    command: Auth,
}

impl AuthArgs {
    pub(super) fn login(target: OciTargetArgs) -> Self {
        Self {
            command: Auth::Login(target),
        }
    }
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

pub(super) fn directory(repo: &Repository) -> Result<PathBuf, ProxyError> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .context(proxy_error::Home2)?;
    let index = home.join(".cache/nixcache-proxy").join(repo.as_str());
    partial::private(
        &index,
        home.metadata()
            .map_err(|error| {
                error
                    .context(partial_error::Io2)
                    .context(proxy_error::Directory2)
            })?
            .uid(),
    )
    .context(proxy_error::Directory2)?;
    Ok(index)
}

pub fn clean(args: CacheArgs) -> Result<(), ProxyError> {
    let Cache::Clean(target) = args.command;
    let (repo, _) = target.resolve().context(proxy_error::Cli2)?;
    let (removed, busy) =
        partial::clear(&directory(&repo).attach()?).context(proxy_error::Clear2)?;
    local_notice!("已清理 {removed} 个未完成归档，跳过 {busy} 个正在下载的归档");
    Ok(())
}

use crate::credentials::CredentialError;

pub(super) fn stored(repo: &Repository, non_interactive: bool) -> Result<Secrets, CredentialError> {
    let bytes = if non_interactive {
        credentials::load_silently(GHCR, repo).attach()?
    } else {
        credentials::load_default(GHCR, repo).attach()?
    };
    let value = str::from_utf8(&bytes)
        .context(credential_error::Encoding2)?
        .trim();
    let credentials = RegistryCredentials::new(value).context(credential_error::InvalidToken2)?;
    Ok(Secrets {
        pat: Zeroizing::new(value.to_owned()),
        credentials,
    })
}

pub(super) fn proxy_secrets(
    repo: &Repository,
    non_interactive: bool,
) -> Result<Secrets, ProxyError> {
    let result = stored(repo, non_interactive);
    if non_interactive {
        result.context(proxy_error::NonInteractive2)
    } else {
        result.context(proxy_error::Credentials2)
    }
}

pub(super) struct Secrets {
    pat: Zeroizing<String>,
    credentials: RegistryCredentials,
}

impl Secrets {
    fn parse(pat: Zeroizing<String>) -> Result<Self, ProxyError> {
        let credentials =
            RegistryCredentials::new(&pat).map_err(|_| proxy_error::Token2.build())?;
        Ok(Self { pat, credentials })
    }

    pub(super) fn credentials(&self) -> RegistryCredentials {
        self.credentials.clone()
    }
}

pub(super) async fn check_package(
    oci: &OciClient<ReqwestTransport>,
) -> Result<(), ProxyIndexError> {
    check_private_package(oci)
        .await
        .attach()
        .map_err(|error| ProxyIndexError::from_project(&error))
}

pub(super) fn prompt_token() -> Result<Secrets, ProxyError> {
    let value = read_secret("请输入本机 GHCR 只读 PAT：").context(proxy_error::Prompt2)?;
    Secrets::parse(Zeroizing::new(value.trim().to_owned())).attach()
}

pub(super) fn from_pipe() -> Result<Secrets, ProxyError> {
    if io::stdin().is_terminal() {
        return proxy_error::Terminal2.fail();
    }
    let mut line = Zeroizing::new(String::new());
    io::stdin()
        .read_line(&mut line)
        .context(proxy_error::ReadSecret2)?;
    Secrets::parse(Zeroizing::new(line.trim().to_owned())).attach()
}

fn invalidate(index: &Path) -> Result<(), ProxyError> {
    let mut failures = Vec::new();
    for entry in fs::read_dir(index).context(proxy_error::Revoke2)? {
        let entry = match entry.context(proxy_error::Revoke2) {
            Ok(entry) => entry,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("local-")
            && name.ends_with(".netrc")
            && let Err(error) = fs::remove_file(entry.path())
            && error.kind() != io::ErrorKind::NotFound
        {
            failures.push(error.context(proxy_error::Revoke2));
        }
    }
    Failures::check(failures).attach()
}

// 注销的三个步骤都要执行。残片锁或目录错误不能掩盖凭据仍然有效的风险。
fn logout_result(
    results: impl IntoIterator<Item = Result<(), ProxyError>>,
) -> Result<(), ProxyError> {
    Failures::check(results.into_iter().filter_map(Result::err).collect())
        .map_err(|error| error.context(proxy_error::Logout2))
}

async fn clear_after_logout(index: &Path) -> Result<(), ProxyError> {
    // 先使会话失效，最多等待两秒，让代理释放正在下载的归档锁。
    for _ in 0..10 {
        if partial::clear(index).context(proxy_error::Clear2)?.1 == 0 {
            return Ok(());
        }
        sleep(Duration::from_millis(200)).await;
    }
    let (_, busy) = partial::clear(index).context(proxy_error::Clear2)?;
    if busy == 0 {
        Ok(())
    } else {
        proxy_error::Busy2 { value: busy }.fail()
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
    let (repo, registry) = target.resolve().context(proxy_error::Cli2)?;
    if matches!(args.command, Auth::Logout(_)) {
        let deleted = credentials::delete(GHCR, &repo).context(proxy_error::DeleteSecret2);
        let index = match directory(&repo).attach() {
            Ok(index) => index,
            Err(error) => return logout_result([deleted, Err(error)]).attach(),
        };
        let revoked = invalidate(&index).attach();
        let cleared = clear_after_logout(&index).await.attach();
        logout_result([deleted, revoked, cleared]).attach()?;
        local_notice!("已注销本机读取凭据并清理残片，未撤销远端 GitHub PAT");
        return Ok(());
    }
    let index_dir = directory(&repo).attach()?;
    let login = matches!(args.command, Auth::Login(_));
    let key = ctx.public_key().context(proxy_error::Cli2)?.to_owned();
    let secrets = if login {
        prompt_token().attach()?
    } else {
        proxy_secrets(&repo, non_interactive).attach()?
    };
    let oci = reader(&registry, &repo, secrets.credentials(), ctx.transport())
        .context(proxy_error::Oci2)?;
    LiveIndex::open(oci, key, None)
        .await
        .context(proxy_error::Index2)?;
    if login {
        credentials::save(GHCR, &repo, secrets.pat.as_bytes())
            .context(proxy_error::Credentials2)?;
        // 写入成功即失效旧会话。回读检查无论成败都不能跳过撤销。
        let revoked = invalidate(&index_dir).attach();
        let verified = match credentials::load(GHCR, &repo).context(proxy_error::VerifySaved2) {
            Ok(saved) if saved.trim_ascii() == secrets.pat.as_bytes() => Ok(()),
            Ok(_) => proxy_error::ReadBack2.fail(),
            Err(error) => Err(error),
        };
        Failures::check(
            [revoked, verified]
                .into_iter()
                .filter_map(Result::err)
                .collect(),
        )
        .attach()?;
    }
    local_notice!("已核实 {repo} 的私有包和生产索引");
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
        SystemRandom::new()
            .fill(&mut secret)
            .context(session_error::Random2)?;
        let password = URL_SAFE_NO_PAD.encode(secret);
        let path = index.join(format!("local-{port}.netrc"));
        let mut tmp = NamedTempFile::new_in(index).context(session_error::Io2)?;
        writeln!(tmp, "machine 127.0.0.1 login nixcache password {password}")
            .context(session_error::Io2)?;
        let ino = tmp
            .persist(&path)
            .context(session_error::Persist2)?
            .metadata()
            .context(session_error::Io2)?
            .ino();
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
                && match path.symlink_metadata() {
                    Ok(meta) => meta.is_file() && meta.ino() == ino,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                    Err(error) => {
                        diagnostic!("无法核实本地代理会话文件，{error}");
                        false
                    }
                };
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

    pub(super) async fn revoked(&self) -> Result<(), ProxyError> {
        loop {
            match self.path.symlink_metadata() {
                Ok(meta) if meta.is_file() && meta.ino() == self.ino => {
                    sleep(Duration::from_millis(200)).await
                }
                Ok(_) => {
                    return Err(session_error::Replaced2
                        .build()
                        .context(proxy_error::SessionFile2));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => {
                    return Err(error
                        .context(session_error::Io2)
                        .context(proxy_error::SessionFile2));
                }
            }
        }
    }

    fn cleanup(&self) -> io::Result<()> {
        let meta = self.path.symlink_metadata()?;
        if meta.is_file() && meta.ino() == self.ino {
            fs::remove_file(&self.path)?;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup()
            && error.kind() != io::ErrorKind::NotFound
        {
            diagnostic!("无法清理本地代理会话文件，{error}");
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
    fn one_invalid_session_cannot_prevent_revoking_others() {
        let dir = tempdir().unwrap();
        for i in 0..2 {
            fs::create_dir(dir.path().join(format!("local-bad{i}.netrc"))).unwrap();
        }
        for i in 0..6 {
            fs::write(dir.path().join(format!("local-{i}.netrc")), b"").unwrap();
        }
        let error = invalidate(dir.path()).unwrap_err();
        assert!(matches!(error, ProxyError::Multiple { value, .. } if value.iter().count() == 2));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn replaced_session_is_not_removed_by_the_old_process() {
        let dir = tempdir().unwrap();
        let prior = Session::open(dir.path(), 37515).unwrap();
        let new = Session::open(dir.path(), 37515).unwrap();
        assert!(matches!(
            prior.revoked().await,
            Err(ProxyError::SessionFile {
                source: SessionError::Replaced { .. },
                ..
            })
        ));
        drop(prior);
        assert!(new.path.exists());
    }

    #[test]
    fn logout_reports_every_failure() {
        let message = logout_result([
            Err(io::Error::from(io::ErrorKind::PermissionDenied)
                .context(credential_error::Io2)
                .context(proxy_error::DeleteSecret2)),
            Err(io::Error::from(io::ErrorKind::PermissionDenied).context(proxy_error::Revoke2)),
            Err(io::Error::from(io::ErrorKind::PermissionDenied)
                .context(partial_error::Io2)
                .context(proxy_error::Clear2)),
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
        session.revoked().await.unwrap();
    }
}
