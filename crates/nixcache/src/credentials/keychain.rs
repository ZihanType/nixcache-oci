//! 只访问与登录写入方式对应的文件式钥匙串。未确认禁止交互时不得发起查找。
use crate::credentials::credential_error;
use backend::{allowed, disable, find};
use error2::prelude::*;
use zeroize::Zeroizing;

use super::{Result, combine};

pub(super) fn lookup(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    let original = allowed().attach()?;
    // 守卫销毁会无条件恢复为允许，原本禁用时不能创建它。
    let guard = original.then(disable).transpose().attach()?;
    let value = match allowed().attach() {
        Ok(false) => find(service, account).attach(),
        Ok(true) => credential_error::InteractionEnabled2.fail(),
        Err(error) => Err(error),
    };
    drop(guard);
    let restored = match allowed().attach() {
        Ok(actual) if actual == original => Ok(()),
        Ok(_) => credential_error::Restore2.fail(),
        Err(error) => Err(error),
    };
    combine(value, restored).attach()
}

#[cfg(not(feature = "test-ghcr"))]
mod backend {
    use security_framework::os::macos::{
        keychain::{KeychainUserInteractionLock, SecKeychain},
        passwords::find_generic_password,
    };
    use zeroize::Zeroizing;

    use super::{Result, credential_error};
    use error2::prelude::*;

    pub(super) fn allowed() -> Result<bool> {
        SecKeychain::user_interaction_allowed().context(credential_error::Security2)
    }

    pub(super) fn disable() -> Result<KeychainUserInteractionLock> {
        SecKeychain::disable_user_interaction().context(credential_error::Security2)
    }

    pub(super) fn find(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
        let (password, _) =
            find_generic_password(None, service, account).context(credential_error::Security2)?;
        Ok(Zeroizing::new(password.to_vec()))
    }
}

// 按系统 API 的语义模拟进程状态和守卫，回环测试与正式程序共用上面的判断。
#[cfg(feature = "test-ghcr")]
mod backend {
    pub(super) use super::super::load as find;
    use super::super::{Result, vault};
    use super::credential_error;
    use error2::prelude::*;
    use nixcache_core::diagnostic;

    pub(super) struct Guard;

    fn control(operation: &str) -> Result<Vec<u8>> {
        let result = vault()
            .attach()?
            .arg(operation)
            .output()
            .context(credential_error::Io2)?;
        if !result.status.success() {
            return credential_error::Simulator2.fail();
        }
        Ok(result.stdout)
    }

    pub(super) fn allowed() -> Result<bool> {
        match control("interaction").attach()?.trim_ascii() {
            b"yes" => Ok(true),
            b"no" => Ok(false),
            _ => credential_error::UnknownState2.fail(),
        }
    }

    pub(super) fn disable() -> Result<Guard> {
        control("disable").attach()?;
        Ok(Guard)
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Err(error) = control("enable").attach() {
                diagnostic!(
                    "模拟钥匙串恢复交互失败\n{}",
                    error.backtrace().error_message()
                );
            }
        }
    }
}
