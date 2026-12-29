# 纯 GHCR 统一发布与增量验收

## 当前方向

[规格](spec.md)保留需求和测试判据。实现与操作以领域决策和使用手册为准。工单 01 至 12 已结案，后续按 [13](issues/13-production-cutover.md)、[14](issues/14-measure-seven.md)、[15](issues/15-observe-and-cancel.md) 的依赖推进。历史记录不授权任何生产操作。

- 平台各自构建并后台上传，收尾补漏，只在整轮[统一提交](../../docs/adr/0038-return-to-ghcr-publication.md)时对外可见。取消即时跨机复用让私有缓存只依赖 GHCR。未交回执的平台不能被当成已续期。
- [按路径保存 narinfo](../../docs/adr/0039-store-narinfo-per-path.md)使不同路径能共享正文，也能在全部可变状态丢失后验签恢复。历史快照无法证明正文当前可用，重建无法还原此前的续期和隔离时间。
- [回执、计划和验收](../../docs/adr/0020-separate-capture-publication-and-verification.md)分别约束捕获范围、提交和独立重试。满 48 小时的原回执不能复用，复验限首次冻结起 24 小时。两者均独立于 [GC 两项期限](../../docs/adr/0003-retain-by-successful-publication.md)。
- [隔离和修复](../../docs/adr/0035-isolate-and-repair-missing-archives.md)区分单路径清单和共享正文。只读验收交付证据，写作业独立复核，故障不能成为签名、续期或扩大删除范围的理由。

### 收尾补查图外运行依赖

本机已有路径可能没有经过代理，也可能仅携带第三方签名。收尾核对目标和本机引用后，允许匿名向固定官方服务补查路径哈希，接受该服务能看到这些哈希的代价。图外路径不能私有签名或上传，缺证拒发平台回执。[完整边界](../../docs/adr/0006-verify-official-substitutes.md#收尾补查图外运行依赖)也适用于重建后的首次构建。

### 收尾核实同派生输出

[失败样本](issues/13-production-cutover.md#故障与修复依据)中的四项官方 404 均对应登记图内未选中的其他输出。静态声明不能证明运行时需要该输出。只在本轮本机确认已选输出对同派生其他输出的实际引用且官方明确缺失时，才可按[归属规则](../../docs/adr/0006-verify-official-substitutes.md#收尾核实同一派生的其他输出)补传。归属判定保留完整引用图，补漏调度排除被拒绝的分支。

## 历史背景

按正文共享的清单无法单独证明路径和签名。首次切换选择从空包开始，原包处置授权已经用完，导入和清理方案均已结束。首次构建未发布，但有效路径清单让重建得以复用上传结果。生产恢复保留了初始空索引，不能抵扣[完全丢失元数据的隔离演练](issues/11-rehearse-migration.md#独立恢复)。

[逐项发布](../streaming-publication/spec.md)和[暖构建对照](../warm-cache-performance/spec.md)只供分析旧方案的取舍。当前七轮实测必须独立取样，不能根据不同输入、不同缓存状态下的总时间推算切换收益。

原始问题、评审与验证记录见[归档版本](https://github.com/ZihanType/nixcache-oci/tree/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/platform-publication)。
