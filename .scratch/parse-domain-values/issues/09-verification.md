Status: ready-for-agent
Blocked by: 01, 02, 03, 04, 05, 06, 07, 08
Resolution: resolved
Resolved on: 2026-12-29

# 验证业务类型的构造和使用

## 问题

给 `StoreHash`、`ContentDigest`、`NarDigest` 标注 `#[must_use]` 后首次试验有 20 处提示。计数仅用于定位，部分调用实际需要完整路径或已验证正文。

## 验收条件

三个 crate 均拒绝 `unused_must_use`。验证直接构造、反序列化、默认值、转换和成功修改。检查受信样本及生产方和消费方，记录实际格式影响。运行格式、Clippy、独立及工作区测试、文档测试、构建和仓库 CI。

## Comments

见[规格](../spec.md)与[类型约束](../../../docs/adr/0041-typed-values-and-errors.md)。

[接口反例](../../../test/test-domain-boundaries.py)在源码副本中检查主诊断的代码和位置。反例覆盖原始字节封存、未复核草稿提交、回执修改、直接反序列化已核对计划和丢弃筛选模式。最后一项单独编译，避免类型错误让编译器跳过未使用结果检查。公共类型的编译失败用例随工作区文档测试运行。

[验证入口](../../../README.md#本地验证)包括成员依赖、类型规则、独立 GHCR 和全工作区测试。[仓库 CI](../../../.github/workflows/ci.yml)使用隔离 Store、模拟注册表和模拟系统凭据。受信路径样本保持归档身份，受控记录只读当前格式。报告可以按运行、尝试和用途读取汇总，这一投影不授权提交或修复。
