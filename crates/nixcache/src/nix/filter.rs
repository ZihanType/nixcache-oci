use crate::NixExecError;
use nixcache_core::signature::nix32;
use std::{ops::Deref, path::Path};

use nixcache_core::{StoreHash, validate_store_path};
use serde::{Deserialize, Serialize};

/// 强类型单个 Nix Store Path 的元数据解析结构 (零动态 DOM 分配)
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NixPathInfoFields {
    /// 完整 store path，例如 `/nix/store/s66mzxpvicwk07gjbjfw9izjfa797vsw-hello-2.12.1`
    #[serde(default)]
    pub path: String,

    /// NAR 包散列值 (如 `sha256:1x94w57b8q8q...`)
    #[serde(default)]
    pub nar_hash: String,

    /// NAR 原始未压缩字节大小
    #[serde(default)]
    pub nar_size: u64,

    /// 直接运行时依赖引用列表
    #[serde(default)]
    pub references: Vec<String>,

    /// 关联的 .drv 路径 (若有)
    #[serde(default)]
    pub deriver: Option<String>,

    /// 签名列表 (支持 `signatures` 和 `sigs` 双别名)
    #[serde(default, alias = "sigs")]
    pub signatures: Vec<String>,

    /// 内容寻址产物标记 (CA)
    #[serde(default)]
    pub ca: Option<String>,

    /// 注册时间戳
    #[serde(default)]
    pub registration_time: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(try_from = "NixPathInfoFields")]
pub struct NixPathInfoItem(NixPathInfoFields);
impl TryFrom<NixPathInfoFields> for NixPathInfoItem {
    type Error = NixExecError;
    fn try_from(fields: NixPathInfoFields) -> Result<Self, Self::Error> {
        validate_store_path(&fields.path)?;
        for reference in &fields.references {
            validate_store_path(reference)?;
        }
        if fields.nar_size == 0 {
            return Err(NixExecError::MissingSize(fields.path));
        }
        if nix32(&fields.nar_hash).is_none() {
            return Err(NixExecError::InvalidHash(fields.path));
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
    pub(crate) fn set_signatures(&mut self, signatures: Vec<String>) {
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

    /// 提取 32 字符 StoreHash
    pub fn store_hash(&self) -> Option<StoreHash> {
        validate_store_path(&self.path).ok()
    }

    /// 提取所有引用的文件名（不带目录前缀）
    pub fn normalized_references(&self) -> Vec<String> {
        self.references
            .iter()
            .map(|r| {
                Path::new(r)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(r)
                    .to_string()
            })
            .collect()
    }
}
