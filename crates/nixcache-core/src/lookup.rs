use std::{collections::HashMap, path::Path};

use error2::prelude::*;

use crate::{
    NarBasename,
    error::{TypeError, type_error},
    types::{IndexEntry, NarDigest, StoreHash},
};

/// 可定位到路径时必须核对完整文件名。
#[must_use]
#[derive(Clone, Debug)]
pub struct NarRequest {
    name: NarBasename,
    hash: Option<StoreHash>,
}

impl TryFrom<NarBasename> for NarRequest {
    type Error = TypeError;

    fn try_from(name: NarBasename) -> Result<Self, TypeError> {
        // 路由名会直接写入上游 URL，禁止解释成额外的路径、查询或片段。
        if !name.contains(".nar")
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
        {
            return type_error::InvalidNarBasename2 {
                raw: name.to_string(),
            }
            .fail();
        }
        let hash = hash_prefix(&name);
        Ok(Self { name, hash })
    }
}

impl NarRequest {
    pub fn parse(name: &str) -> Result<Self, TypeError> {
        Self::try_from(name.parse::<NarBasename>().attach()?).attach()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// `None` 表示归档名没有可用于索引查询的 Store 哈希，可能是普通上游文件名。
    pub fn hash(&self) -> Option<&StoreHash> {
        self.hash.as_ref()
    }

    pub fn matches(&self, entry: &IndexEntry) -> bool {
        entry.nar_basename() == self.name()
    }

    /// 私有文件名只允许完整的 Store 哈希和固定扩展名。旧链接即使未命中也不能转发。
    pub fn is_private_archive(&self) -> bool {
        self.hash()
            .is_some_and(|hash| self.name.is_private_for(hash))
    }

    /// `None` 表示文件名与条目不匹配，本条目不能提供该归档。
    pub fn resolve(&self, entry: IndexEntry) -> Option<NarDigest> {
        self.matches(&entry).then(|| entry.nar_digest.clone())
    }
}

/// 从 store 路径字符串中提取 32 字符 Nix 散列值 (强类型)
/// `None` 表示路径末段没有可识别的 Store 哈希，此处只尝试提取候选。
pub fn extract_store_hash(store_path: &str) -> Option<StoreHash> {
    hash_prefix(Path::new(store_path).file_name()?.to_str()?)
}

/// `None` 表示文件名前缀无法用于私有路径查询，仍可按完整上游文件名处理。
fn hash_prefix(name: &str) -> Option<StoreHash> {
    #[expect(
        clippy::disallowed_methods,
        reason = "文件名可能是普通上游归档，前缀不符合 Store 哈希时没有可查的私有路径"
    )]
    let hash = StoreHash::parse(name.get(..32)?).ok();
    hash
}

/// 从 store 路径字符串中提取 32 字符 Nix 散列值切片
/// `None` 表示路径没有完整的哈希前缀，不能返回字符串切片。
pub fn extract_store_hash_str(store_path: &str) -> Option<&str> {
    let name = Path::new(store_path).file_name().and_then(|n| n.to_str())?;
    name.get(..32)
}

/// 从 URL 或 narinfo 行提取 NAR 文件名 (如 "hot.nar.xz")
pub fn extract_nar_basename(url_or_path: &str) -> &str {
    let trimmed = url_or_path.trim();
    if let Some(rest) = trimmed.strip_prefix("URL: nar/") {
        rest.split_whitespace().next().unwrap_or(rest)
    } else if let Some(rest) = trimmed.strip_prefix("URL: ") {
        let path = rest.split_whitespace().next().unwrap_or(rest);
        path.rsplit('/').next().unwrap_or(path)
    } else if let Some(rest) = trimmed.strip_prefix("nar/") {
        rest.split_whitespace().next().unwrap_or(rest)
    } else {
        trimmed.rsplit('/').next().unwrap_or(trimmed)
    }
}

/// 从 IndexEntry 集合中构建高效的 NAR 文件名到 Blob Digest 的反向查找表 (O(1) 零文本解析开销)
pub fn build_nar_lookup_map<K>(entries: &HashMap<K, IndexEntry>) -> HashMap<String, NarDigest> {
    let mut map = HashMap::with_capacity(entries.len());
    for entry in entries.values() {
        let nar_name = entry.nar_basename();
        if !nar_name.is_empty() {
            map.insert(nar_name.to_string(), entry.nar_digest.clone());
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NarInfoMeta, fixtures::fields};

    #[test]
    fn nar_lookup_requires_exact_name() {
        let name = "00000000000000000000000000000001.nar.zst";
        let request = NarRequest::parse(name).unwrap();
        assert!(request.hash().is_some());
        assert!(request.is_private_archive());
        assert!(
            !NarRequest::parse("abc.nar.zst")
                .unwrap()
                .is_private_archive()
        );
        assert!(
            !NarRequest::parse(&name.replace(".nar.", "x.nar."))
                .unwrap()
                .is_private_archive()
        );
        assert!(
            !NarRequest::parse(&name.replace("zst", "xz"))
                .unwrap()
                .is_private_archive()
        );
        let mut input = fields(request.hash().unwrap(), "pkg");
        let mut meta = (*input.narinfo_meta).clone();
        meta.nar_basename = name.parse().unwrap();
        input.narinfo_meta = NarInfoMeta::try_from(meta).unwrap();
        let entry = IndexEntry::try_from(input).unwrap();
        assert!(request.resolve(entry.clone()).is_some());
        assert!(
            NarRequest::parse(&name.replace("zst", "xz"))
                .unwrap()
                .resolve(entry.clone())
                .is_none()
        );
        assert!(extract_store_hash_str(&format!("{}文", "x".repeat(31))).is_none());
    }
}
