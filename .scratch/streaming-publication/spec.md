Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-27

# 历史方案 · 构建过程中逐项发布

该方案已完成当时的验收，现由[纯 GHCR 统一发布](../platform-publication/spec.md)取代。为了让第二台机器在第一台机器仍在构建时就能读取产物，曾使用 Worker 和 D1 管理授权、逐项生效及跨机接手。代价是独立的设备凭据、服务配额、跨服务恢复和更复杂的引用检查。

保留后台上传、范围核实、收尾补漏、依赖保护和冻结验收。当前仅在[整轮提交](../../docs/adr/0038-return-to-ghcr-publication.md)后对外可见。

下表只作历史索引，不授权部署、删除、使用个人凭据或变更套餐。

| 工单 | 结论 |
| --- | --- |
| [01 CI 以短期身份读取空的生产索引](issues/01-metadata-access.md) | 当时已验收 |
| [02 在私有性核实后启用原名缓存包](issues/02-private-package.md) | 当时已验收 |
| [03 核实构建通知中的产物归属](issues/03-build-notifications.md) | 当时已验收 |
| [04 发布并从另一台机器取回单个产物](issues/04-publish-one.md) | 当时已验收 |
| [05 用两项独立凭据持续读取私有缓存](issues/05-personal-proxy.md) | 当时已验收 |
| [06 运行依赖就绪后由同轮其他机器接手发布](issues/06-publish-closure.md) | 当时已验收 |
| [07 在后续目标完成前跨机复用新产物](issues/07-stream-upload.md) | 当时已验收 |
| [08 收尾补漏并生成可在重跑中沿用的平台回执](issues/08-finish-receipts.md) | 当时已验收 |
| [09 冻结验收快照并只读重试原范围](issues/09-freeze-verification.md) | 当时已验收 |
| [10 保护仍被引用的依赖并安全回收归档](issues/10-collect-unreferenced.md) | 当时已验收 |
| [11 从备份或时间点恢复缓存并作废旧设备令牌](issues/11-backup-restore.md) | 当时已验收 |
| [12 区分构建复用来源并报告发布耗时和免费额度](issues/12-usage-report.md) | 当时已验收 |
| [13 验证三仓协同交付和原名切换流程](issues/13-integrate-release.md) | 当时已验收 |

[完整规格与附属材料](https://github.com/ZihanType/nixcache-oci/tree/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/streaming-publication)
