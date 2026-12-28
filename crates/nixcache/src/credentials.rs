//! 读取令牌与附件密钥使用不同的服务名。秘密只经过系统 API 或匿名管道。
//! 回环测试工具只允许使用显式注入的模拟程序，禁止在 PATH 中搜索系统凭据库。
use std::{error::Error, result};

#[cfg(any(target_os = "macos", feature = "test-ghcr"))]
use std::sync::Mutex;

#[cfg(feature = "test-ghcr")]
use std::{env, path::PathBuf};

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

type Result<T> = result::Result<T, Box<dyn Error>>;

pub(crate) fn load_silently(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    if service.is_empty() || account.is_empty() {
        return Err("凭据服务或账号为空".into());
    }
    #[cfg(any(target_os = "macos", feature = "test-ghcr"))]
    {
        let _access = ACCESS.lock().map_err(|_| "无法独占凭据库")?;
        keychain::lookup(service, account)
    }
    // secret-tool 关闭标准输入仍可能请求桌面解锁，不能在无交互验证中启动。
    #[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
    Err("无法保证系统凭据库无交互读取".into())
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn save(service: &str, account: &str, value: &[u8]) -> Result<()> {
    let _access = ACCESS.lock().map_err(|_| "无法独占凭据库")?;
    Ok(set_generic_password(service, account, value)?)
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn load(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    let _access = ACCESS.lock().map_err(|_| "无法独占凭据库")?;
    Ok(Zeroizing::new(get_generic_password(service, account)?))
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn delete(service: &str, account: &str) -> Result<()> {
    let _access = ACCESS.lock().map_err(|_| "无法独占凭据库")?;
    Ok(delete_generic_password(service, account)?)
}

#[cfg(feature = "test-ghcr")]
fn vault() -> Result<Command> {
    let path = env::var_os("NIXCACHE_TEST_VAULT")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("未指定模拟凭据库")?;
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
        .ok_or("无法打开凭据输入管道")?
        .write_all(value);
    let status = child.wait()?;
    result?;
    if !status.success() {
        return Err("凭据写入失败".into());
    }
    Ok(())
}

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
pub(crate) fn load(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    let output = vault()?
        .args(["lookup", "service", service, "account", account])
        .output()?;
    if !output.status.success() {
        return Err("无法访问系统凭据库或凭据尚未保存".into());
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
        return Err("凭据删除失败".into());
    }
    Ok(())
}
