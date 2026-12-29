//! 读取令牌与附件密钥使用不同的服务名。秘密只经过系统 API 或匿名管道。
//! 回环测试工具只允许使用显式注入的模拟程序，禁止在 PATH 中搜索系统凭据库。
pub(crate) mod attachment;

use std::{fs::TryLockError, io, result};

#[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
use secret_service::Error as ServiceError;
use thiserror::Error;

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
use security_framework::base::Error as SecurityError;

#[cfg(any(target_os = "macos", feature = "test-ghcr"))]
use std::sync::Mutex;

#[cfg(feature = "test-ghcr")]
use crate::fixtures;

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};

use zeroize::Zeroizing;

#[cfg(any(target_os = "macos", feature = "test-ghcr"))]
mod keychain;

// 钥匙串的交互许可是进程级状态，所有凭据访问都要等静默查找恢复原状态。
#[cfg(any(target_os = "macos", feature = "test-ghcr"))]
static ACCESS: Mutex<()> = Mutex::new(());

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("无法取得当前用户的主目录")]
    Home,
    #[error("无法独占本机附件密钥写入，{0}")]
    Busy(#[source] TryLockError),
    #[error("凭据库已有同名或多条匹配记录")]
    Duplicate,
    #[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
    #[error("Secret Service 操作失败")]
    Service(#[from] ServiceError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error("凭据服务或账号为空")]
    EmptyIdentity,
    #[cfg(any(target_os = "macos", feature = "test-ghcr"))]
    #[error("无法独占凭据库")]
    AccessLock,
    #[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
    #[error("无法保证系统凭据库无交互读取")]
    InteractionUnsupported,
    #[cfg(feature = "test-ghcr")]
    #[error("未指定模拟凭据库")]
    MissingVault,
    #[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
    #[error("无法打开凭据输入管道")]
    MissingPipe,
    #[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
    #[error("凭据写入失败")]
    Save,
    #[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
    #[error("无法访问系统凭据库或凭据尚未保存")]
    Lookup,
    #[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
    #[error("凭据删除失败")]
    Delete,
    #[cfg(any(target_os = "macos", feature = "test-ghcr"))]
    #[error("无法确认已禁止钥匙串交互")]
    InteractionEnabled,
    #[cfg(any(target_os = "macos", feature = "test-ghcr"))]
    #[error("未恢复钥匙串交互状态")]
    Restore,
    #[cfg(feature = "test-ghcr")]
    #[error("模拟凭据库操作失败")]
    Simulator,
    #[cfg(feature = "test-ghcr")]
    #[error("未知凭据库交互状态")]
    UnknownState,
}

type Result<T> = result::Result<T, CredentialError>;

pub(crate) fn load_silently(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    if service.is_empty() || account.is_empty() {
        return Err(CredentialError::EmptyIdentity);
    }
    #[cfg(any(target_os = "macos", feature = "test-ghcr"))]
    {
        let _access = ACCESS.lock().map_err(|_| CredentialError::AccessLock)?;
        keychain::lookup(service, account)
    }
    // secret-tool 关闭标准输入仍可能请求桌面解锁，不能在无交互验证中启动。
    #[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
    Err(CredentialError::InteractionUnsupported)
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn save(service: &str, account: &str, value: &[u8]) -> Result<()> {
    let _access = ACCESS.lock().map_err(|_| CredentialError::AccessLock)?;
    Ok(set_generic_password(service, account, value)?)
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn load(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    let _access = ACCESS.lock().map_err(|_| CredentialError::AccessLock)?;
    Ok(Zeroizing::new(get_generic_password(service, account)?))
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn delete(service: &str, account: &str) -> Result<()> {
    let _access = ACCESS.lock().map_err(|_| CredentialError::AccessLock)?;
    Ok(delete_generic_password(service, account)?)
}

#[cfg(feature = "test-ghcr")]
fn vault() -> Result<Command> {
    let path = fixtures::get()
        .test_vault
        .clone()
        .filter(|path| path.is_absolute())
        .ok_or(CredentialError::MissingVault)?;
    Ok(Command::new(path))
}

#[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
fn vault() -> Result<Command> {
    Ok(Command::new("secret-tool"))
}

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
pub(crate) fn save(service: &str, account: &str, value: &[u8]) -> Result<()> {
    let mut child = vault()?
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
        .spawn()?;
    let result = child
        .stdin
        .take()
        .ok_or(CredentialError::MissingPipe)?
        .write_all(value);
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err(CredentialError::Save);
    }
    Ok(())
}

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
pub(crate) fn load(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    let output = vault()?
        .args(["lookup", "service", service, "account", account])
        .output()?;
    if !output.status.success() {
        return Err(CredentialError::Lookup);
    }
    Ok(Zeroizing::new(output.stdout))
}

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
pub(crate) fn delete(service: &str, account: &str) -> Result<()> {
    if !vault()?
        .args(["clear", "service", service, "account", account])
        .status()?
        .success()
    {
        return Err(CredentialError::Delete);
    }
    Ok(())
}
