Status: ready-for-agent
Blocked by: 04, 07, 08, 09
Resolution: resolved
Resolved on: 2026-12-28

# 10 三仓切换到纯 GHCR 工具和日常流程

在集成环境将工具、公共 CI、私有配置接到同一版接口。个人代理、双平台构建、预热、统计、回收和恢复均可脱离 Cloudflare 运行。

关联[规格](../spec.md)中的用户故事 1、18、19、20、23、33。

前置工单为 [04 只用 GHCR 读取凭据启动个人代理并支持无交互验证](04-read-only-proxy.md)、[07 隔离、修复和回收私有归档](07-protect-archives.md)、[08 增量验收、每日完整验收和并行报告](08-verify-and-report.md)、[09 在单台 Linux Runner 从路径清单重建索引](09-recover-index.md)。

## 验收条件

- [x] 两平台并行构建各自全部目标，同平台共享 Store。保留普通提交、私有派发、手动构建、每四小时预热和定时补验。来源分支限制可选，本项目不启用，工作流和凭据权限检查继续生效。
- [x] 日常流程只依赖 GHCR，三仓核对权限与工具版本。
- [x] 配置和安装产物固定在同一工具版本，保留各主机的只读策略和分段配置。核对三仓输入契约、触发来源、互斥、重试、加密材料和公开报告。
- [x] 以纯 GHCR 为主入口运行 Nix 端到端测试，回环模拟注册表和凭据。真实配置构建使用对应平台的 Runner，Apple Silicon 工具在本机验证。更新用法、发行说明和维护说明。

## Comments

三仓本地集成核对了工具版本、工作流和私有配置的接口，验证了回环服务和模拟凭据。发行验证见 [12](12-release.md)，实际切换见 [13](13-production-cutover.md)。

[原始验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/platform-publication/issues/10-integrate-repositories.md)
