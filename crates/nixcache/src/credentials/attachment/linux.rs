//! secret-tool lookup 的退出状态不能区分缺失与读取失败。写入附件密钥前必须
//! 查询所有集合，锁定项同样占用该身份。静默读取继续走 credentials 的独立入口。
use std::collections::HashMap;

use secret_service::{EncryptionType, SecretService};
use zeroize::Zeroizing;

use super::CredentialError;

pub(super) struct Vault(SecretService<'static>);

impl Vault {
    pub(super) async fn connect() -> Result<Self, CredentialError> {
        Ok(Self(SecretService::connect(EncryptionType::Dh).await?))
    }

    pub(super) async fn lookup(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, CredentialError> {
        let matches = self.0.search_items(attributes(service, account)).await?;
        let item = match (matches.unlocked.as_slice(), matches.locked.as_slice()) {
            ([], []) => return Ok(None),
            ([item], []) => item,
            ([], [item]) => {
                item.unlock().await?;
                item.ensure_unlocked().await?;
                item
            }
            _ => return Err(CredentialError::Duplicate),
        };
        Ok(Some(Zeroizing::new(item.get_secret().await?)))
    }

    pub(super) async fn insert(
        &self,
        service: &str,
        account: &str,
        value: &[u8],
    ) -> Result<(), CredentialError> {
        let collection = self.0.get_default_collection().await?;
        if collection.is_locked().await? {
            collection.unlock().await?;
            collection.ensure_unlocked().await?;
        }
        // Secret Service 的 replace=false 只允许新增，属性本身不保证唯一。
        collection
            .create_item(
                "NixCache",
                attributes(service, account),
                value,
                false,
                "text/plain",
            )
            .await?;
        Ok(())
    }
}

fn attributes<'a>(service: &'a str, account: &'a str) -> HashMap<&'a str, &'a str> {
    HashMap::from([("service", service), ("account", account)])
}
