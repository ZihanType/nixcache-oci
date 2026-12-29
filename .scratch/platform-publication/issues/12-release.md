Status: ready-for-agent
Blocked by: 11
Resolution: resolved
Resolved on: 2026-12-28

# 12 三仓集成与发行验收

[候选验证](https://github.com/ZihanType/nixcache-oci/actions/runs/52272866165)、[发行运行](https://github.com/ZihanType/nixcache-oci/actions/runs/52278124084)和 [Nix 接入](https://github.com/ZihanType/nixcache-oci/actions/runs/52278124077)均通过。工具源码 `863b2a5` 与[清单提交](https://github.com/ZihanType/nixcache-oci/commit/01016b583e8ff384ea0640a1167f6c84d801b39c)之间仅清单变化。核对了三份发行件的来源、架构和摘要，以及三仓调用契约。

## Comments

当次 Apple Silicon 真机通过安装、复用、签名完整性和命令帮助检查。只对该次发行有效。与[独立恢复演练](11-rehearse-migration.md#独立恢复)相比，仅调整构建登记时固定输出路径的核对，未改变恢复逻辑。生产和个人设备的验收独立记录在 [13](13-production-cutover.md)。

[原始验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/platform-publication/issues/12-release.md)
