Status: ready-for-agent
Blocked by: 01
Resolution: resolved
Resolved on: 2026-12-30

# 迁移 nixcache-core 的解析与业务错误

检查[核心错误](../../../crates/nixcache-core/src/error.rs)和 [JSON 解析](../../../crates/nixcache-core/src/json.rs)。按调用方判断失败时需要的范围划分枚举。保持转换入口和解析结果的类型约束，同步调整下游调用与测试。

## 验收条件

- 从原始输入触发重复键、语法错误、字段类型不符，分别核对业务分类、输入位置、第三方来源和项目调用位置。编码失败仍能单独识别。
- [narinfo 校验](../../../crates/nixcache-core/tests/validation.rs)区分重复字段、缺少字段和无效值。独立校验失败保留每一项。相同业务原因出现在不同调用点时，业务判断保持一致。
- 核对已有索引、受控清单、内容摘要和签名的固定样本。传播位置不进入这些持久格式。

## Comments

移除核心成员的 thiserror 直接依赖。SizeField 仅表示字段名。保留 JSON 的四类失败和 narinfo 的字段级判断。独立校验会留下各自的传播位置。核心成员 56 项测试通过，含 JSON 输入位置与来源、三项并列失败、签名、摘要、账本和回执样本。下游成员及测试通过编译检查。
