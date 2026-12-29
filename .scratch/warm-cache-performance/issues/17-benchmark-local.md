Status: ready-for-agent
Blocked by: 02, 06, 12, 13, 14, 15
Resolution: resolved
Resolved on: 2026-12-27

# 17 本地全链路性能对照

[历史方案](../spec.md) · 当时已验收。

## Comments

由 `2451671` 对照 `4fa4885`，100 至 10,000 条路径的 48 对本机样本全部通过。整轮 46 对更快，收尾 45 对更快，正文传输字节相同。SQL 查询和写行减少但读行增加。曾定位隔离视图全表扫描，回环结果不能外推线上收益。

[原始取舍与验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/warm-cache-performance/issues/17-benchmark-local.md)
