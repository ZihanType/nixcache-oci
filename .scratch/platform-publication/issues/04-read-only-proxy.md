Status: ready-for-agent
Blocked by: 02
Resolution: resolved
Resolved on: 2026-12-28

# 04 只用 GHCR 读取凭据启动个人代理并支持无交互验证

个人设备使用独立只读凭据从 GHCR 获取索引与归档，不再需要 Worker 设备登记。远程维护时可以明确禁止任何交互授权。

关联[规格](../spec.md)中的用户故事 18、19、20、30、33。

前置工单为 [02 恢复纯 GHCR 的分片索引、账本和读取](02-ghcr-snapshot.md)。

## 验收条件

- [x] 常驻及临时代理保留仅私有和允许官方上游两种入口，验证隔离状态、签名、归档内容、分段续传和重试。个人设备不能发布或删除。
- [x] 使用独立空缓存和给定快照测试仅私有下载。凭据缺失、被拒绝或需要交互时退出，禁止触发系统窗口、提示密码、静默改用旧代理或回源。
- [x] 无交互模式覆盖实际系统凭据读取边界。使用模拟凭据库验证拒绝时不泄漏凭据、不产生可用会话、不发未经授权的请求、不循环尝试。自动测试不读取真实钥匙串。
- [x] 测试动态获取空闲端口，客户端显式连接同一个测试端口，避免干扰常驻服务。保留本机验证二进制的操作说明。

## Comments

2026-12-28，本地 `integration/platform-publication` 从 `fe3754b` 快进至 `e756562`，包含 `130d9c7` 和 `1862ba5`。实施者在合并工单 03 的版本上通过原生与 `test-ghcr` 构建、两种配置的 Clippy、`nixcache-ghcr` 117 项和 `nixcache` 93 项测试、`--ghcr-snapshot`、ShellCheck、nixfmt 与 Nix 解析。合入后复查 `git diff --check fe3754b..e756562`、`python3 test/test-workspace-deps.py`、`bash test/test-e2e.sh --personal` 和 `python3 nix/tests/cache-control.py`（38 项），均通过。

个人代理测试用独立伪终端和模拟凭据库核对登录、注销、静默读取与附件解密。无法确认交互已禁用时不查询凭据，拒绝授权时不发远端请求、不生成会话或就绪文件。原生 Nix 通过动态分配的同一回环端口从指定快照的 `/private` 入口复制到空 Store 并验签。9 MiB 样本覆盖分段重试、跨进程续传和等长损坏，另核对已撤下的条目、上游分流与拒绝写入。

本次只用回环 GHCR 和模拟上游，未访问真实钥匙串或生产包。Linux 无法保证 `secret-tool` 静默读取时会直接停止。操作与限制见[个人设备](../../../docs/operations.md#个人设备)，正式发行件的本机验证见[发行说明](../../../docs/releases.md#在-apple-silicon-本机验证候选清单)。实际迁移探针与清理派发由[工单 13](13-production-cutover.md)核实。
