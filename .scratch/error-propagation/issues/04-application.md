Status: ready-for-agent
Blocked by: 03

# 合并 nixcache 的重复错误并保留命令行为

[构建错误](../../../crates/nixcache/src/error.rs)与[代理错误](../../../crates/nixcache/src/server/error.rs)相互包装，让共享索引读取也依赖两套错误。共用操作直接返回表达自身失败的类型，单纯向上传递时只记录位置。

## 验收条件

- 检查[生产索引读取](../../../crates/nixcache/src/production.rs)等重复变体。仅缺公钥的发生位置不同可以合并，公钥缺失和不匹配仍须区分。保留可操作的运行时信息。
- [附件写入](../../../crates/nixcache/src/artifact.rs)分别在创建、写入、同步时失败，能够从相同 I/O 变体定位实际失败步骤。按同一原则审查整个成员及测试中的错误定义。
- [代理下载](../../../crates/nixcache/src/server/download.rs)保留重试、未命中、不可用和完整性故障的区别。通过[命令入口](../../../crates/nixcache/src/main.rs)和 [Nix 包装器](../../../nix/cache-control.sh)验证代理完整性故障退出 65 并阻止回源。其他命令各自保持原有退出码和成功标准输出。
