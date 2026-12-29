Status: ready-for-agent
Blocked by: 17
Resolution: resolved
Resolved on: 2026-12-27

# 18 真实 Cloudflare 元数据基准

[历史方案](../spec.md) · 当时已验收。

## Comments

独立云端对照 `2451671` 和 `6180c8e`。最终三次完全命中的收尾中位数 35.329 秒，整段 55.555 秒。SQL 从 29,814 次降到 8,094 次，读行从 139,852 增至 155,792。增量仅一个样本，冷轮开销反而增加。不能据此判断真实双平台耗时或免费额度。

[原始取舍与验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/warm-cache-performance/issues/18-benchmark-cloud-metadata.md)
