use std::{collections::HashMap, path::Path};

use crate::types::{CacheIndexRoot, IndexEntry, NarDigest, StoreHash};

/// 原生代理与 Worker 使用相同的归档定位规则。可定位到路径时必须核对完整文件名。
pub struct NarRequest<'a> {
    name: &'a str,
    hash: Option<StoreHash>,
}

impl<'a> NarRequest<'a> {
    pub fn new(value: &'a str) -> Self {
        let name = extract_nar_basename(value);
        let hash = name.get(..32).and_then(|s| StoreHash::parse(s).ok());
        Self { name, hash }
    }

    pub fn hash(&self) -> Option<&StoreHash> {
        self.hash.as_ref()
    }

    pub fn resolve(&self, entry: IndexEntry) -> Option<NarDigest> {
        (entry.nar_basename() == self.name).then_some(entry.nar_digest)
    }

    /// 非标准名称仅能在当前快照仍引用的分片中反查。过期时间由各运行时管理。
    pub fn cached(
        &self,
        root: &CacheIndexRoot,
        id: u16,
        blob: &str,
        names: &HashMap<String, NarDigest>,
    ) -> Option<NarDigest> {
        if self.hash.is_some() || root.find_shard_by_id(id)?.blob_digest != blob {
            return None;
        }
        names.get(self.name).cloned()
    }
}

/// 从 store 路径字符串中提取 32 字符 Nix 散列值 (强类型)
pub fn extract_store_hash(store_path: &str) -> Option<StoreHash> {
    let name = Path::new(store_path).file_name().and_then(|n| n.to_str())?;
    StoreHash::parse(name.get(..32)?).ok()
}

/// 从 store 路径字符串中提取 32 字符 Nix 散列值切片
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
    } else if let Some(pos) = trimmed.rfind('/') {
        &trimmed[pos + 1..]
    } else {
        trimmed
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

    #[test]
    fn nar_lookup_requires_exact_name_and_current_shard() {
        let name = "00000000000000000000000000000001.nar.zst";
        let request = NarRequest::new(name);
        assert!(request.hash().is_some());
        let mut entry = IndexEntry::default();
        entry.narinfo_meta.nar_basename = name.to_owned();
        assert!(request.resolve(entry.clone()).is_some());
        assert!(
            NarRequest::new(&name.replace("zst", "xz"))
                .resolve(entry.clone())
                .is_none()
        );
        let mut root = CacheIndexRoot::new("test/repo", "ghcr.io");
        let names = HashMap::from([("other.nar".into(), entry.nar_digest)]);
        let other = NarRequest::new("nar/other.nar");
        assert!(other.cached(&root, 0, "old", &names).is_none());
        let shard = root.shards.first_mut().unwrap();
        shard.blob_digest = "active".into();
        assert!(other.cached(&root, 0, "active", &names).is_some());
        assert!(other.cached(&root, 0, "old", &names).is_none());
        assert!(request.cached(&root, 0, "active", &names).is_none());
        assert!(extract_store_hash_str(&format!("{}文", "x".repeat(31))).is_none());
    }
}
