Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-27
Blocked by: 08

# 09 隔离传播、读取与回收

[历史方案](../spec.md) · 当时已验收。

## Comments

回环验证了经官方引用传播的隔离。只回收已失去所有有效引用的归档，隔离本身不能刷新时间。

[原始取舍与验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/warm-cache-performance/issues/09-propagate-isolation.md)
