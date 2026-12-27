//! 读取令牌与附件密钥使用不同的服务名。秘密只经过系统 API 或匿名管道。
//! 回环测试工具在 macOS 也走可隔离的 secret-tool，避免触及真实钥匙串。
use std::{error::Error, result};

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

type Result<T> = result::Result<T, Box<dyn Error>>;

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn save(service: &str, account: &str, value: &[u8]) -> Result<()> {
    Ok(set_generic_password(service, account, value)?)
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn load(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    Ok(Zeroizing::new(get_generic_password(service, account)?))
}

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
pub(crate) fn delete(service: &str, account: &str) -> Result<()> {
    Ok(delete_generic_password(service, account)?)
}

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
pub(crate) fn save(service: &str, account: &str, value: &[u8]) -> Result<()> {
    let mut child = Command::new("secret-tool")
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
    let output = Command::new("secret-tool")
        .args(["lookup", "service", service, "account", account])
        .output()?;
    if !output.status.success() {
        return Err("无法访问系统凭据库或凭据尚未保存".into());
    }
    Ok(Zeroizing::new(output.stdout))
}

#[cfg(any(not(target_os = "macos"), feature = "test-ghcr"))]
pub(crate) fn delete(service: &str, account: &str) -> Result<()> {
    if !Command::new("secret-tool")
        .args(["clear", "service", service, "account", account])
        .status()?
        .success()
    {
        return Err("凭据删除失败".into());
    }
    Ok(())
}
