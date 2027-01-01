//! 系统凭据库只保存个人代理使用的 GHCR 令牌。秘密只经过系统 API 或匿名管道。
//! 回环测试工具只允许使用显式注入的模拟程序，禁止在 PATH 中搜索系统凭据库。
use error2::prelude::*;

use std::{io, result};

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
use {
    security_framework::{
        base::Error as SecurityError,
        passwords::{delete_generic_password, get_generic_password, set_generic_password},
    },
    security_framework_sys::base::errSecItemNotFound,
};

#[cfg(any(target_os = "macos", feature = "test-ghcr"))]
use std::sync::Mutex;

#[cfg(feature = "test-ghcr")]
use crate::fixtures;

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
use std::{
    io::Write,
    process::{Command, ExitStatus, Stdio},
};

use nixcache_ghcr::CredentialsError;
use zeroize::Zeroizing;

#[cfg(any(target_os = "macos", feature = "test-ghcr"))]
mod keychain;

// 钥匙串的交互许可是进程级状态，所有凭据访问都要等静默查找恢复原状态。
#[cfg(any(target_os = "macos", feature = "test-ghcr"))]
static ACCESS: Mutex<()> = Mutex::new(());

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum CredentialError {
    #[error2(display("凭据操作同时出现两个错误，{first}，{source}"))]
    Both {
        first: Box<CredentialError>,
        source: Box<CredentialError>,
    },
    #[error2(display("保存的 GHCR 凭据编码无效"))]
    Encoding {
        source: std::str::Utf8Error,
        backtrace: Backtrace,
    },
    #[error2(display("保存的 GHCR 凭据格式无效"))]
    InvalidToken { source: CredentialsError },
    #[error2(display("{source}"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
    #[error2(display("{source}"))]
    Security {
        source: SecurityError,
        backtrace: Backtrace,
    },
    #[error2(display("凭据服务或账号为空"))]
    EmptyIdentity { backtrace: Backtrace },
    #[cfg(any(target_os = "macos", feature = "test-ghcr"))]
    #[error2(display("无法独占凭据库"))]
    AccessLock { backtrace: Backtrace },
    #[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
    #[error2(display("无法保证系统凭据库无交互读取"))]
    InteractionUnsupported { backtrace: Backtrace },
    #[cfg(feature = "test-ghcr")]
    #[error2(display("未指定模拟凭据库"))]
    MissingVault { backtrace: Backtrace },
    #[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
    #[error2(display("无法打开凭据输入管道"))]
    MissingPipe { backtrace: Backtrace },
    #[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
    #[error2(display("凭据写入失败，{status}"))]
    Save {
        status: ExitStatus,
        backtrace: Backtrace,
    },
    #[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
    #[error2(display("无法访问系统凭据库或凭据尚未保存，{status}"))]
    Lookup {
        status: ExitStatus,
        backtrace: Backtrace,
    },
    #[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
    #[error2(display("凭据删除失败，{status}"))]
    Delete {
        status: ExitStatus,
        backtrace: Backtrace,
    },
    #[cfg(any(target_os = "macos", feature = "test-ghcr"))]
    #[error2(display("无法确认已禁止钥匙串交互"))]
    InteractionEnabled { backtrace: Backtrace },
    #[cfg(any(target_os = "macos", feature = "test-ghcr"))]
    #[error2(display("未恢复钥匙串交互状态"))]
    Restore { backtrace: Backtrace },
    #[cfg(feature = "test-ghcr")]
    #[error2(display("模拟凭据库操作失败"))]
    Simulator { backtrace: Backtrace },
    #[cfg(feature = "test-ghcr")]
    #[error2(display("未知凭据库交互状态"))]
    UnknownState { backtrace: Backtrace },
}

type Result<T> = result::Result<T, CredentialError>;

/// 日常读取在 macOS 上禁止弹窗。主动管理凭据时直接调用 load。
pub(crate) fn load_default(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    if cfg!(any(target_os = "macos", feature = "test-ghcr")) {
        load_silently(service, account).attach()
    } else {
        load(service, account).attach()
    }
}

pub(crate) fn load_silently(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    if service.is_empty() || account.is_empty() {
        return credential_error::EmptyIdentity2.fail();
    }
    #[cfg(any(target_os = "macos", feature = "test-ghcr"))]
    {
        let _access = ACCESS
            .lock()
            .map_err(|_| credential_error::AccessLock2.build())?;
        keychain::lookup(service, account).attach()
    }
    // secret-tool 关闭标准输入仍可能请求桌面解锁，不能在无交互验证中启动。
    #[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
    credential_error::InteractionUnsupported2.fail()
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn save(service: &str, account: &str, value: &[u8]) -> Result<()> {
    let _access = ACCESS
        .lock()
        .map_err(|_| credential_error::AccessLock2.build())?;
    set_generic_password(service, account, value).context(credential_error::Security2)
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn load(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    let _access = ACCESS
        .lock()
        .map_err(|_| credential_error::AccessLock2.build())?;
    Ok(Zeroizing::new(
        get_generic_password(service, account).context(credential_error::Security2)?,
    ))
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn delete(service: &str, account: &str) -> Result<()> {
    let _access = ACCESS
        .lock()
        .map_err(|_| credential_error::AccessLock2.build())?;
    deletion(delete_generic_password(service, account)).attach()
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
fn deletion(result: result::Result<(), SecurityError>) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.code() == errSecItemNotFound => Ok(()),
        Err(error) => Err(error.context(credential_error::Security2)),
    }
}

#[cfg(feature = "test-ghcr")]
fn vault() -> Result<Command> {
    let path = fixtures::get()
        .test_vault
        .clone()
        .filter(|path| path.is_absolute())
        .context(credential_error::MissingVault2)?;
    Ok(Command::new(path))
}

#[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
fn vault() -> Result<Command> {
    Ok(Command::new("secret-tool"))
}

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
pub(crate) fn save(service: &str, account: &str, value: &[u8]) -> Result<()> {
    let mut child = vault()
        .attach()?
        .args([
            "store",
            "--label=NixCache",
            "service",
            service,
            "account",
            account,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context(credential_error::Io2)?;
    let result = child
        .stdin
        .take()
        .context(credential_error::MissingPipe2)?
        .write_all(value)
        .context(credential_error::Io2);
    let finished = child
        .wait()
        .context(credential_error::Io2)
        .and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                credential_error::Save2 { status }.fail()
            }
        });
    combine(result, finished).attach()
}

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
pub(crate) fn load(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    let output = vault()
        .attach()?
        .args(["lookup", "service", service, "account", account])
        .stderr(Stdio::null())
        .output()
        .context(credential_error::Io2)?;
    let bytes = Zeroizing::new(output.stdout);
    if !output.status.success() {
        return credential_error::Lookup2 {
            status: output.status,
        }
        .fail();
    }
    Ok(bytes)
}

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
pub(crate) fn delete(service: &str, account: &str) -> Result<()> {
    let status = vault()
        .attach()?
        .args(["clear", "service", service, "account", account])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context(credential_error::Io2)?;
    if !status.success() {
        return credential_error::Delete2 { status }.fail();
    }
    Ok(())
}

fn combine<T>(value: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (value, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error.attach()),
        (Err(first), Err(second)) => Err(second.context(credential_error::Both2 {
            first: Box::new(first),
        })),
    }
}

#[cfg(all(test, target_os = "macos", not(feature = "test-ghcr")))]
#[test]
fn only_confirmed_absence_completes_a_repeated_deletion() {
    use security_framework_sys::base::errSecAuthFailed;
    assert!(deletion(Err(SecurityError::from_code(errSecItemNotFound))).is_ok());
    assert!(deletion(Err(SecurityError::from_code(errSecAuthFailed))).is_err());
}
