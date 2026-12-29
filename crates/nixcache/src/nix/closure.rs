use std::path::Path;

use nixcache_core::StoreHash;

pub struct ClosureEngine;

impl ClosureEngine {
    /// 所有已捕获路径都作为保留根，按 StoreHash 排序去重。
    pub fn extract_gc_roots<'a>(
        target_roots: impl IntoIterator<Item = &'a String>,
    ) -> Vec<StoreHash> {
        let mut roots: Vec<StoreHash> = target_roots
            .into_iter()
            .filter_map(|p| Path::new(p).file_name().and_then(|n| n.to_str())?.get(..32))
            .filter_map(|h| StoreHash::parse(h).ok())
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }
}
