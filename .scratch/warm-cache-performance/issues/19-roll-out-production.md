Status: ready-for-agent
Blocked by: 18
Resolution: resolved
Resolved on: 2026-12-28

# 19 备份并切换生产版本

[历史方案](../spec.md) · 当时已验收。

## Comments

[正式私有派发](https://github.com/ZihanType/public-nix-ci/actions/runs/52151395154/attempts/1)成功，Linux 和 macOS 收尾分别用时 210.985 和 405.056 秒。主要等待位于排空后、索引刷新前。本机 2,479 项派生预演从串行 180.959 秒降至合批 4.455 秒，输出逐项一致。定位了候选优化，不能据此宣告生产性能达标。

[原始取舍与验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/warm-cache-performance/issues/19-roll-out-production.md)
