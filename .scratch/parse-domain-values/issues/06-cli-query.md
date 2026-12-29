Status: ready-for-agent
Blocked by: 02
Resolution: resolved
Resolved on: 2026-12-29

# 在调用前解析参数和查询条件

## 问题

空白监听地址回退到默认值。空匹配模式能通过核心接口匹配任意名称，CLI 已有局部检查。两个合法大小 `u64::MAX` 和 1 相加会使测试构建溢出。

## 验收条件

显式无效输入必须报错。业务层区分凭据来源、预览与确认、平台、仓库和目标，避免互斥组合。约束查询条件和结果，验证汇总不会溢出或与条目矛盾。

## Comments

见[规格](../spec.md)与[类型约束](../../../docs/adr/0041-typed-values-and-errors.md)。

显式空白地址、空文件名、冲突的凭据来源和空过滤模式在解析时失败。监听保留 IPv4 与方括号 IPv6。查询结果只读，大小合计使用 u128，测试覆盖 u64::MAX 加一及只读借用。见 [CLI 测试](../../../crates/nixcache/src/cli.rs)与[核心查询](../../../crates/nixcache-core/src/filter.rs)。
