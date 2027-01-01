Status: ready-for-agent
Blocked by: 03
Resolution: resolved
Resolved on: 2026-12-30

# 合并 nixcache 的重复错误并保留命令行为

[构建错误](../../../crates/nixcache/src/error.rs)与[代理错误](../../../crates/nixcache/src/server/error.rs)相互包装，让共享索引读取也依赖两套错误。共用操作直接返回表达自身失败的类型，单纯向上传递时只记录位置。

## 验收条件

- 检查[生产索引读取](../../../crates/nixcache/src/production.rs)等重复变体。仅缺公钥的发生位置不同可以合并，公钥缺失和不匹配仍须区分。保留可操作的运行时信息。
- [附件写入](../../../crates/nixcache/src/artifact.rs)分别在创建、写入、同步时失败，能够从相同 I/O 变体定位实际失败步骤。按同一原则审查整个成员及测试中的错误定义。
- [代理下载](../../../crates/nixcache/src/server/download.rs)保留重试、未命中、不可用和完整性故障的区别。通过[命令入口](../../../crates/nixcache/src/main.rs)和 [个人代理控制](../../../crates/nixcache/src/server/control.rs)验证代理完整性故障阻止回源。工具自身和主命令的退出状态按 [ADR 0049](../../../docs/adr/0049-separate-command-status-from-diagnostics.md) 区分。

## Comments

合并生产索引缺少公钥的重复变体，消除构建与代理错误的循环包装。移除以错误为目标的 From 实现，跨类型传播在调用处给出上下文。补签和复用统计共用布尔判断，验收缺少可信签名时才构造拒收错误。保留下载错误供重试和完整性判断、工作流类别供持久化、代理分类供退出码和公开状态使用。创建、写入和同步附件的三个故障位置均已验证。

[真实 Nix 和回环 GHCR](https://github.com/ZihanType/nixcache-oci/actions/runs/52704689652)与[包装器和独立 daemon](https://github.com/ZihanType/nixcache-oci/actions/runs/52705238309)已通过。本机使用合成凭据和长度不符的索引，核实个人代理启动失败退出 65，公开标准输出为空。
