Status: needs-triage

# 待实现：声明缓存包的预期可见性

目前仅支持私有缓存，不提供 `visibility` 参数。出现独立的公开缓存需求后，再评估 CLI 的 `--visibility` 和 Action 的 `visibility`。参数只声明期望，不能主动修改远端可见性。

## 验收前需明确

- 明确公开包允许存放的内容，覆盖构建源码、提前上传的归档、路径清单、来源和历史快照。使用独立的测试包，不转换生产缓存。
- 私有模式核实私有性并确认拒绝匿名拉取。公开模式须正向核实匿名可读。可见性不符、未知或为 internal 时停止。
- 保留包归属、初始化标记、独立公钥验签、写入授权及删除保护。明确初始化流程和个人设备的读取凭据策略。

## Comments

[GitHub 的可见性规则](https://docs.github.com/en/packages/learn-github-packages/configuring-a-packages-access-control-and-visibility)允许匿名拉取公开容器包，公开后不能再改回私有。当前设计见[初始化决策](../../../docs/adr/0016-initialize-cache-explicitly.md)。
