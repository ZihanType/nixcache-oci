Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-31
Blocked by: 02, 04

# 05 为解密和报告显式选择本机窗口

实现[本机解密和报告](../spec.md#本机解密和报告)。SSH 和桌面 AI 进程都可能重定向标准输入，不能按它猜测用户所在位置。

## 验收条件

- [x] 两平台的登录、临时令牌、初始化和导入的业务秘密均从控制终端隐藏读取。显式传入令牌的管道仍只传递令牌。保留备份密码处理、二次确认和取消恢复行为。
- [x] 仅 `artifact decrypt` 和 `report` 接受 `--allow-dialog`。密钥来源与交互方式分别解析。报告支持 `--non-interactive`，与解密采用相同的冲突规则。非法组合在询问或访问凭据库前拒绝。
- [x] 使用备份且显式允许窗口时，macOS 使用系统隐藏输入，Linux 使用 [Zenity 密码窗口](https://manpages.ubuntu.com/manpages/focal/man1/zenity.1.html)。[Home Manager](../../../nix/home-manager.nix) 为 Linux 客户端提供依赖，保持原生发行文件可按摘要校验。独立使用时说明依赖。缺少工具、窗口不可用、取消、空白和错误密码均不产生解密结果，不自动改用终端。
- [x] 已保存密钥不询问备份密码。macOS 在允许窗口时可请求系统授权。Linux 沿用 Secret Service。保留[报告按需取密钥](../../../crates/nixcache/src/report/input.rs)的顺序，不含加密内容的报告不触发解锁。为 Ubuntu 个人配置提供可验证的接入路径，不在通用代码中写入主机名。
- [x] 测试覆盖标准输入为终端或管道、有无控制终端、显式和默认模式、模拟窗口取消及凭据库拒绝。模拟程序和正式入口共用选择逻辑。禁止记录密码、密钥及外部程序原始输出。
- [x] 更新[加密附件](../../../docs/operations.md#加密附件)、[历史报告](../../../docs/operations.md#历史报告)和本机验证说明。分别展示 SSH 终端与本机 AI 等待用户输入的调用。

## Comments

系统授权窗口与工具询问备份密码的窗口用途不同。批准读取已存密钥不会替代解密备份所需的密码。

2026-12-31 [两平台验收通过](../spec.md#comments)。自动化使用隔离工具与模拟凭据，不涉及真实用户授权。
