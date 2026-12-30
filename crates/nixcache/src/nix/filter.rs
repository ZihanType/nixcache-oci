//! 构建回执读取完整路径元数据。Nix CLI 的列表、映射和缺失值只由驱动层解析。
use crate::error::nix_exec_error;
use error2::prelude::*;
use nixcache_core::error::type_error;
use std::{num::NonZeroU64, ops::Deref};

use nixcache_core::{
    ContentAddress, NixHash, NixSignature, StoreBasename, StoreHash, StorePath, TypeError,
};
use serde::{Deserialize, Serialize};
use time::UtcDateTime;

use crate::NixExecError;

/// Nix CLI 和回执都以非负 Unix 秒传递注册时间。
#[must_use]
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(try_from = "u64", into = "u64")]
pub struct RegistrationTime(UtcDateTime);

impl TryFrom<u64> for RegistrationTime {
    type Error = TypeError;
    fn try_from(at: u64) -> Result<Self, Self::Error> {
        let invalid = || {
            type_error::InvalidTimestamp2 {
                value: at.to_string(),
            }
            .build()
        };
        let secs = i64::try_from(at).map_err(|_| invalid())?;
        UtcDateTime::from_unix_timestamp(secs)
            .map(Self)
            .map_err(|_| invalid())
    }
}

impl From<RegistrationTime> for u64 {
    fn from(at: RegistrationTime) -> Self {
        at.0.unix_timestamp().unsigned_abs()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NixPathInfoFields {
    pub path: StorePath,
    pub nar_hash: NixHash,
    pub nar_size: NonZeroU64,
    pub references: Vec<StorePath>,
    pub deriver: Option<StorePath>,
    pub signatures: Vec<NixSignature>,
    pub ca: Option<ContentAddress>,
    pub registration_time: Option<RegistrationTime>,
}

#[must_use]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(try_from = "NixPathInfoFields")]
pub struct NixPathInfoItem(NixPathInfoFields);

impl TryFrom<NixPathInfoFields> for NixPathInfoItem {
    type Error = NixExecError;
    fn try_from(fields: NixPathInfoFields) -> Result<Self, Self::Error> {
        if let Some(path) = &fields.deriver
            && !path.ends_with(".drv")
        {
            return Err(type_error::InvalidDeriver2 {
                value: path.to_string(),
            }
            .build()
            .context(nix_exec_error::Path2));
        }
        Ok(Self(fields))
    }
}

impl Deref for NixPathInfoItem {
    type Target = NixPathInfoFields;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl NixPathInfoItem {
    pub(crate) fn set_signatures(&mut self, signatures: Vec<NixSignature>) {
        self.0.signatures = signatures;
    }
    #[cfg(test)]
    pub(crate) fn into_fields(self) -> NixPathInfoFields {
        self.0
    }

    /// 官方查询跳过 derivation。显式根或运行时引用仍需捕获和验签。
    pub(crate) fn is_ignored(&self) -> bool {
        self.path.ends_with(".drv")
    }
    pub fn store_hash(&self) -> &StoreHash {
        self.path.hash()
    }
    pub fn normalized_references(&self) -> Vec<StoreBasename> {
        self.references
            .iter()
            .map(|r| r.basename().clone())
            .collect()
    }
}
