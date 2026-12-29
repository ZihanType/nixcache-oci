//! 仅隔离测试进程使用显式模拟程序。模拟协议用退出码 3 表示确认不存在，
//! 退出码 1 等其他失败不具备这个含义。仅新增命令与普通凭据的 store 分离。
use std::{io::Write, path::PathBuf, process::Stdio};

use zeroize::Zeroizing;

use super::{super::vault, CredentialError};

pub(super) struct Vault;
pub(super) fn directory() -> Result<PathBuf, CredentialError> {
    let command = vault()?;
    PathBuf::from(command.get_program())
        .parent()
        .map(PathBuf::from)
        .ok_or(CredentialError::MissingVault)
}

impl Vault {
    pub(super) async fn connect() -> Result<Self, CredentialError> {
        Ok(Self)
    }
    pub(super) async fn lookup(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, CredentialError> {
        let output = vault()?
            .args(["lookup", "service", service, "account", account])
            .output()?;
        match output.status.code() {
            Some(0) => Ok(Some(Zeroizing::new(output.stdout))),
            Some(3) => Ok(None),
            _ => Err(CredentialError::Lookup),
        }
    }
    pub(super) async fn insert(
        &self,
        service: &str,
        account: &str,
        value: &[u8],
    ) -> Result<(), CredentialError> {
        let mut child = vault()?
            .args(["insert", "service", service, "account", account])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let result = child
            .stdin
            .take()
            .ok_or(CredentialError::MissingPipe)?
            .write_all(value);
        let status = child.wait()?;
        result?;
        if status.success() {
            Ok(())
        } else {
            Err(CredentialError::Save)
        }
    }
}
