Status: wontfix

# 历史方案 · 暖构建性能与外部元数据成本

[问题样本](https://github.com/ZihanType/public-nix-ci/actions/runs/52081652638)中，Linux 构建耗时 2 分 55 秒，收尾 18 分 59 秒。macOS 分别为 1 分 37 秒和 13 分 33 秒。重复登记、远端逐路径复查和派生预演可能比实际构建更慢，上传字节数不能单独解释耗时。

01 至 19 已完成当时的验收。17 至 19 分别是本地对照、云端元数据对照和生产样本，测试范围不同。保留分段计时、已核实结果复用、隔离传播与独立复验。当前生产策略见[收尾复用](../../docs/adr/0034-reuse-verified-results-during-capture.md)和[修复证据](../../docs/adr/0035-isolate-and-repair-missing-archives.md)。

20 至 24 的原计划已停止。七轮实测和稳定性核实转交[统一发布](../platform-publication/spec.md)，两项 D1 额度试验取消。没有未完成的云端基准任务需要从本目录恢复。

下表只作历史索引，不授权部署、删除、使用个人凭据或变更套餐。

| 工单 | 结论 |
| --- | --- |
| [01 构建耗时与成本计量](issues/01-measure-build-cost.md) | 当时已验收 |
| [02 加快构建前准备](issues/02-prepare-build.md) | 当时已验收 |
| [03 复用已核实的捕获结果](issues/03-reuse-capture-evidence.md) | 当时已验收 |
| [04 批量登记复用](issues/04-register-reuse-batches.md) | 当时已验收 |
| [05 失败与重跑时精确续期](issues/05-renew-partial-rounds.md) | 当时已验收 |
| [06 在线切回逐项登记](issues/06-switch-batch-mode.md) | 当时已验收 |
| [07 集中核对归档和受控清单](issues/07-verify-archive-manifests.md) | 当时已验收 |
| [08 独立复核并隔离缺失归档](issues/08-confirm-and-isolate.md) | 当时已验收 |
| [09 隔离传播、读取与回收](issues/09-propagate-isolation.md) | 当时已验收 |
| [10 自动补建受控清单](issues/10-repair-managed-manifest.md) | 当时已验收 |
| [11 自动补传缺失归档](issues/11-restore-missing-archives.md) | 当时已验收 |
| [12 修复后自动复验](issues/12-reverify-repaired-snapshot.md) | 当时已验收 |
| [13 备份及恢复隔离状态](issues/13-restore-quarantine-evidence.md) | 当时已验收 |
| [14 消除收尾重复远端检查](issues/14-finish-only-missing-work.md) | 当时已验收 |
| [15 完善免费额度报告](issues/15-reconcile-usage.md) | 当时已验收 |
| [16 演练两类冷构建的资源隔离](issues/16-rehearse-cold-isolation.md) | 当时已验收 |
| [17 本地全链路性能对照](issues/17-benchmark-local.md) | 当时已验收 |
| [18 真实 Cloudflare 元数据基准](issues/18-benchmark-cloud-metadata.md) | 当时已验收 |
| [19 备份并切换生产版本](issues/19-roll-out-production.md) | 当时已验收 |
| [20 真实双平台七轮验收](issues/20-validate-seven-builds.md) | 已转交 |
| [21 连续三日稳态观测](issues/21-observe-three-days.md) | 已转交 |
| [22 B · 完全冷启动实测](issues/22-measure-full-cold-start.md) | 已取消 |
| [23 A · 仅元数据重建实测](issues/23-measure-metadata-rebuild.md) | 已取消 |
| [24 取消付费可行性评估](issues/24-assess-free-tier.md) | 已转交 |

[完整规格与附属材料](https://github.com/ZihanType/nixcache-oci/tree/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/warm-cache-performance)
