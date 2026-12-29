Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-27

# 16 演练两类冷构建的资源隔离

[历史方案](../spec.md) · 当时已验收。

## Comments

复现了额外读取入口污染冷样本、并发建包和重复上传。隔离读写身份后回环复测通过，未在真实生产缓存演练。

[原始取舍与验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/warm-cache-performance/issues/16-rehearse-cold-isolation.md)
