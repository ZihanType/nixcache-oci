//! 仅隔离测试进程使用显式模拟程序。模拟协议用退出码 3 表示确认不存在，
//! 退出码 1 等其他失败不具备这个含义。仅新增命令与普通凭据的 store 分离。
use crate::credentials::credential_error;
use error2::prelude::*;
use std::{io::Write, path::PathBuf, process::Stdio};

use zeroize::Zeroizing;

use super::{super::vault, CredentialError};

pub(super) struct Vault;
pub(super) fn directory() -> Result<PathBuf, CredentialError> {
    let command = vault().attach()?;
    PathBuf::from(command.get_program())
        .parent()
        .map(PathBuf::from)
        .context(credential_error::MissingVault2)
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
        let output = vault()
            .attach()?
            .args(["lookup", "service", service, "account", account])
            .output()
            .context(credential_error::Io2)?;
        match output.status.code() {
            Some(0) => Ok(Some(Zeroizing::new(output.stdout))),
            Some(3) => Ok(None),
            _ => credential_error::Lookup2.fail(),
        }
    }
    pub(super) async fn insert(
        &self,
        service: &str,
        account: &str,
        value: &[u8],
    ) -> Result<(), CredentialError> {
        let mut child = vault()
            .attach()?
            .args(["insert", "service", service, "account", account])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context(credential_error::Io2)?;
        let result = child
            .stdin
            .take()
            .context(credential_error::MissingPipe2)?
            .write_all(value);
        let status = child.wait().context(credential_error::Io2)?;
        result.context(credential_error::Io2)?;
        if status.success() {
            Ok(())
        } else {
            credential_error::Save2.fail()
        }
    }
}
