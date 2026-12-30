//! 仅用于新建或导入附件密钥。普通读取凭据允许主动更新，不能共用写入接口。
use crate::credentials::credential_error;
use error2::prelude::*;
#[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
mod linux;

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
mod macos;

#[cfg(feature = "test-ghcr")]
mod simulator;

#[cfg(all(not(target_os = "macos"), not(feature = "test-ghcr")))]
use linux::Vault;

#[cfg(all(target_os = "macos", not(feature = "test-ghcr")))]
use macos::Vault;

#[cfg(feature = "test-ghcr")]
use simulator::Vault;

use super::CredentialError;
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
use zeroize::Zeroizing;

/// 同一用户的初始化和导入共享锁，覆盖首次查询、只增、回读以及可选的补发。
/// 不删除锁文件，避免并发调用分别锁定新旧 inode。文件不保存任何凭据。
pub(crate) struct LockedVault {
    _lock: File,
    vault: Vault,
}

fn lock(parent: &Path) -> Result<File, CredentialError> {
    fs::create_dir_all(parent).context(credential_error::Io2)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(parent.join("nixcache-artifact-key.lock"))
        .context(credential_error::Io2)?;
    file.try_lock().context(credential_error::Busy2)?;
    Ok(file)
}

impl LockedVault {
    pub(crate) async fn acquire() -> Result<Self, CredentialError> {
        #[cfg(not(feature = "test-ghcr"))]
        let dir = std::env::home_dir()
            .filter(|p| p.is_absolute())
            .context(credential_error::Home2)?
            .join(".cache");
        #[cfg(feature = "test-ghcr")]
        let dir = simulator::directory().attach()?;
        let guard = lock(&dir).attach()?;
        Ok(Self {
            _lock: guard,
            vault: Vault::connect().await.attach()?,
        })
    }
    pub(crate) async fn lookup(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, CredentialError> {
        self.vault.lookup(service, account).await.attach()
    }
    pub(crate) async fn insert(
        &self,
        service: &str,
        account: &str,
        value: &[u8],
    ) -> Result<(), CredentialError> {
        self.vault.insert(service, account, value).await.attach()
    }
}

#[cfg(test)]
mod tests {
    use super::{CredentialError, lock};
    use std::fs::TryLockError;
    use tempfile::tempdir;

    #[test]
    fn competing_import_cannot_observe_an_empty_slot() {
        let temp = tempdir().unwrap();
        let first = lock(temp.path()).unwrap();
        assert!(matches!(
            lock(temp.path()),
            Err(CredentialError::Busy {
                source: TryLockError::WouldBlock,
                ..
            })
        ));
        drop(first);
        assert!(lock(temp.path()).is_ok());
    }
}
