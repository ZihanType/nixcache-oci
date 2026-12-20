//! 按相同 StoreHash 顺序比较各候选分片数。这里只计条目内容，不含根描述符和清单。
use std::collections::HashMap;

use nixcache_core::{IndexEntry, StoreHash, nix_base32_val};
use rmp_serde::to_vec_named;
use serde::{Deserialize, Serialize};
use zstd::bulk::compress;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Layout {
    pub shards: usize,
    pub nonempty: usize,
    pub total: usize,
    pub largest: usize,
}

pub fn compare(entries: &HashMap<StoreHash, IndexEntry>) -> Result<Vec<Layout>, String> {
    let mut ordered = entries.iter().collect::<Vec<_>>();
    ordered.sort_unstable_by_key(|(hash, _)| *hash);
    // 单文件、两种候选粒度及 v9 的两字符前缀基线。
    [1, 32, 64, 1024]
        .into_iter()
        .map(|shards| {
            let mut sizes = vec![Vec::new(); shards];
            for (hash, entry) in &ordered {
                let bytes = hash.as_bytes();
                let first = usize::from(nix_base32_val(bytes[0]).expect("validated hash"));
                let second = usize::from(nix_base32_val(bytes[1]).expect("validated hash"));
                sizes[(first * 32 + second) * shards / 1024].push((hash, entry));
            }
            let mut layout = Layout {
                shards,
                nonempty: 0,
                total: 0,
                largest: 0,
            };
            for rows in sizes.into_iter().filter(|r| !r.is_empty()) {
                let raw = to_vec_named(&rows).map_err(|e| e.to_string())?;
                let size = compress(&raw, 3).map_err(|e| e.to_string())?.len();
                layout.nonempty += 1;
                layout.largest = layout.largest.max(size);
                layout.total += size;
            }
            Ok(layout)
        })
        .collect()
}
