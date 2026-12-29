Status: ready-for-agent
Blocked by: 06
Resolution: resolved
Resolved on: 2026-12-27

# 10 保护仍被引用的依赖并安全回收归档

[历史方案](../spec.md) · 当时已验收。

## Comments

恰满期限与超过一秒分别测试，另覆盖跨平台共享、引用环和删除中断。保护可达依赖的规则保留，具体期限由 GC 调用方指定。

[原始取舍与验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/streaming-publication/issues/10-collect-unreferenced.md)
