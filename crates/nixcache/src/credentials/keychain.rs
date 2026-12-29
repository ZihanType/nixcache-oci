//! 只访问与登录写入方式对应的文件式钥匙串。未确认禁止交互时不得发起查找。
use backend::{allowed, disable, find};
use zeroize::Zeroizing;

use super::{CredentialError, Result};

pub(super) fn lookup(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    let original = allowed()?;
    // 守卫销毁会无条件恢复为允许，原本禁用时不能创建它。
    let guard = original.then(disable).transpose()?;
    if allowed()? {
        return Err(CredentialError::InteractionEnabled);
    }
    let value = find(service, account);
    drop(guard);
    if allowed()? != original {
        return Err(CredentialError::Restore);
    }
    value
}

#[cfg(not(feature = "test-ghcr"))]
mod backend {
    use security_framework::os::macos::{
        keychain::{KeychainUserInteractionLock, SecKeychain},
        passwords::find_generic_password,
    };
    use zeroize::Zeroizing;

    use super::Result;

    pub(super) fn allowed() -> Result<bool> {
        Ok(SecKeychain::user_interaction_allowed()?)
    }

    pub(super) fn disable() -> Result<KeychainUserInteractionLock> {
        Ok(SecKeychain::disable_user_interaction()?)
    }

    pub(super) fn find(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
        let (password, _) = find_generic_password(None, service, account)?;
        Ok(Zeroizing::new(password.to_vec()))
    }
}

// 按系统 API 的语义模拟进程状态和守卫，回环测试与正式程序共用上面的判断。
#[cfg(feature = "test-ghcr")]
mod backend {
    pub(super) use super::super::load as find;
    use super::super::{CredentialError, Result, vault};

    pub(super) struct Guard;

    fn control(operation: &str) -> Result<Vec<u8>> {
        let result = vault()?.arg(operation).output()?;
        if !result.status.success() {
            return Err(CredentialError::Simulator);
        }
        Ok(result.stdout)
    }

    pub(super) fn allowed() -> Result<bool> {
        match control("interaction")?.trim_ascii() {
            b"yes" => Ok(true),
            b"no" => Ok(false),
            _ => Err(CredentialError::UnknownState),
        }
    }

    pub(super) fn disable() -> Result<Guard> {
        control("disable")?;
        Ok(Guard)
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = control("enable");
        }
    }
}
