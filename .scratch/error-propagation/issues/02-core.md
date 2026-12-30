Status: ready-for-agent
Blocked by: 01

# 迁移 nixcache-core 的解析与业务错误

检查[核心错误](../../../crates/nixcache-core/src/error.rs)和 [JSON 解析](../../../crates/nixcache-core/src/json.rs)。按调用方判断失败时需要的范围划分枚举。保持转换入口和解析结果的类型约束，同步调整下游调用与测试。

## 验收条件

- 从原始输入触发重复键、语法错误、字段类型不符，分别核对业务分类、输入位置、第三方来源和项目调用位置。编码失败仍能单独识别。
- [narinfo 校验](../../../crates/nixcache-core/tests/validation.rs)区分重复字段、缺少字段和无效值。独立校验失败保留每一项。相同业务原因出现在不同调用点时，业务判断保持一致。
- 核对已有索引、受控清单、内容摘要和签名的固定样本。传播位置不进入这些持久格式。
