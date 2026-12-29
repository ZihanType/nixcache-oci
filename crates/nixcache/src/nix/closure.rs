use nixcache_core::{StoreHash, StorePath};

pub struct ClosureEngine;

impl ClosureEngine {
    /// 所有已捕获路径都作为保留根，按 StoreHash 排序去重。
    pub fn extract_gc_roots<'a>(
        target_roots: impl IntoIterator<Item = &'a StorePath>,
    ) -> Vec<StoreHash> {
        let mut roots: Vec<StoreHash> = target_roots
            .into_iter()
            .map(|path| path.hash().clone())
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }
}
