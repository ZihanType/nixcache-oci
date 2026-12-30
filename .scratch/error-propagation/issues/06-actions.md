Status: ready-for-agent
Blocked by: 05
Resolution: resolved
Resolved on: 2026-12-30

# 交付重试或降级后成功的加密诊断

[命令入口](../../../crates/nixcache/src/main.rs)在公开 CI 只打印允许的内容。[封装脚本](../../../actions/private-run.sh)即使加密全部标准错误也无法还原传播链。由工具提供私有诊断，持有附件密钥的步骤负责加密交付。

## 验收条件

- 核对[捕获](../../../actions/capture/action.yml)、[发布](../../../actions/finish/action.yml)、[验收](../../../actions/verify/action.yml)、[回收](../../../actions/gc/action.yml)、[报告](../../../actions/report/action.yml)及代理的交付路径。正常成功无额外诊断。因故障重试或改用备用方式后成功且具备加密条件时，交付七天密文，与是否启用构建观测无关。
- 用合成的令牌、签名地址和外部输出验证公开范围，解密后逐项核对传播链。加密或上传附带诊断失败时只公开固定告警并保留原任务结果。不得将明文作为备用附件。
- [修复材料](../../../actions/verify/download.sh)仍须验收失败且明确缺失或冲突才可交付两天。为直接调用的修复和复验领取提供独立的诊断输出，保留原验收证据输入。测试覆盖其他阶段失败但验收成功的运行。
- 更新[操作说明](../../../docs/operations.md#加密附件)、[发布测试](../../../test/publication-actions.test.mjs)和[验收测试](../../../test/tier-verification.test.mjs)，核对无故障成功、故障后成功、最终失败和诊断交付失败。

## Comments

已核对无故障、先失败后成功、最终失败、附带诊断加密失败的退出状态和附件范围。真实 CLI 测试核对了公开提示、本地传播链、密文与解密结果。
