Status: ready-for-agent
Blocked by: 01, 02, 03, 04, 05, 06, 07, 08

# 验证业务类型的构造和使用

## 问题

给 `StoreHash`、`ContentDigest`、`NarDigest` 标注 `#[must_use]` 后首次试验有 20 处提示。计数仅用于定位，部分调用实际需要完整路径或已验证正文。

## 验收条件

三个 crate 均拒绝 `unused_must_use`。验证直接构造、反序列化、默认值、转换和成功修改。检查受信样本及生产方和消费方，记录实际格式影响。运行格式、Clippy、独立及工作区测试、文档测试、构建和仓库 CI。

## Comments

见[规格](../spec.md)与[类型约束](../../../docs/adr/0041-typed-values-and-errors.md)。
