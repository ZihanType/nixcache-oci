//! 附件密钥沿用通用密码的服务名和账号。新增冲突交给调用方重新读取，禁止覆盖。
use crate::credentials::credential_error;
use core_foundation::data::CFData;
use error2::prelude::*;
use security_framework::{
    base::Error as SecError,
    item::{ItemAddOptions as AddOptions, ItemAddValue, ItemClass},
    passwords::get_generic_password,
};
use security_framework_sys::base::{errSecDuplicateItem, errSecItemNotFound};
use zeroize::Zeroizing;

use crate::credentials::{ACCESS, CredentialError};

#[must_use]
pub(super) struct Vault;

impl Vault {
    pub(super) async fn connect() -> Result<Self, CredentialError> {
        Ok(Self)
    }

    pub(super) async fn lookup(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, CredentialError> {
        let _access = ACCESS
            .lock()
            .map_err(|_| credential_error::AccessLock2.build())?;
        lookup_result(get_generic_password(service, account)).attach()
    }

    pub(super) async fn insert(
        &self,
        service: &str,
        account: &str,
        value: &[u8],
    ) -> Result<(), CredentialError> {
        let _access = ACCESS
            .lock()
            .map_err(|_| credential_error::AccessLock2.build())?;
        // add 只调用 SecItemAdd。通用密码的 set 接口会在遇到重复条目时更新已有值。
        AddOptions::new(ItemAddValue::Data {
            class: ItemClass::generic_password(),
            data: CFData::from_buffer(value),
        })
        .set_service(service)
        .set_account_name(account)
        .add()
        .map_err(insert_error)
    }
}

fn lookup_result(
    result: Result<Vec<u8>, SecError>,
) -> Result<Option<Zeroizing<Vec<u8>>>, CredentialError> {
    match result {
        Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
        Err(error) if error.code() == errSecItemNotFound => Ok(None),
        Err(error) => Err(error.context(credential_error::Security2)),
    }
}

fn insert_error(error: SecError) -> CredentialError {
    if error.code() == errSecDuplicateItem {
        credential_error::Duplicate2.build()
    } else {
        error.context(credential_error::Security2)
    }
}

#[cfg(test)]
mod tests {
    use security_framework_sys::base::{errSecAuthFailed, errSecIO};

    use super::*;

    #[test]
    fn only_item_not_found_means_absent() {
        assert!(lookup_result(Ok(Vec::new())).unwrap().is_some());
        let missing = SecError::from_code(errSecItemNotFound);
        assert!(lookup_result(Err(missing)).unwrap().is_none());
        for code in [errSecAuthFailed, errSecIO, errSecDuplicateItem] {
            assert!(
                matches!(lookup_result(Err(SecError::from_code(code))), Err(CredentialError::Security { source: error, .. }) if error.code() == code)
            );
        }
    }

    #[test]
    fn only_duplicate_insert_requests_a_reread() {
        assert!(matches!(
            insert_error(SecError::from_code(errSecDuplicateItem)),
            CredentialError::Duplicate { .. }
        ));
        for code in [errSecAuthFailed, errSecIO, errSecItemNotFound] {
            assert!(
                matches!(insert_error(SecError::from_code(code)), CredentialError::Security { source: error, .. } if error.code() == code)
            );
        }
    }
}
