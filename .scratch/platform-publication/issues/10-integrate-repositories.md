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
- [x] 日常工具和工作流移除 Worker、D1、设备注册、旧备份、用量统计和旧复用模式依赖。只保留一次性导入所需的独立入口，不影响上线前正在使用的生产服务。
- [x] 配置和安装产物固定在同一工具版本，保留各主机的只读策略和分段配置。核对三仓输入契约、触发来源、互斥、重试、加密材料和公开报告。
- [x] 以纯 GHCR 为主入口运行 Nix 端到端测试，回环模拟注册表和凭据。真实配置构建使用对应平台的 Runner，Apple Silicon 工具在本机验证。更新用法、发行说明和维护说明。

## Comments

2026-12-28，三仓本地 `integration/platform-publication` 均已快进。工具仓从 `90faf86` 合入 `cee6313`，公共 CI 仓从 `f038a5d` 合入 `a486cd8`，私有配置仓从 `9088ea2` 经 `9ffe38d` 合入 `7aec0f2`。最后一次修正让 DNS 分流服务说明与实际保留的两个域名一致。三仓 `git diff --check` 通过。

合入后独立核对 18 处 Action 调用的版本、必填项、输入和引用输出，确认三仓共用私有包和信任配置。公共仓 68 项 Node 测试通过，含原生 CLI、真实 Nix 合成 flake、双平台矩阵、同平台共享依赖、定时补验、互斥、失败重试、加密附件及公开摘要。私有仓模拟同一提交两次派发得到不同的关联码，核对了监听命令。来源分支筛选可选，本项目不启用。日常流程已移除旧服务依赖，一次性导入及隔离恢复演练见 [11](11-rehearse-migration.md)。

用原生 Nix 2.35.6+1 和离线 Cargo 分别构建并复制两个版本。Apple Silicon 原生程序的 `codesign` 校验、`nixcache 14.0.0` 版本及命令帮助通过。`test-ghcr` 配合回环注册表和模拟凭据通过 `--ghcr-snapshot`、`--personal`、`--publication`、`--retention`、`--isolation`、`--rebuild`、`--stream-proofs`。个人代理测试在沙箱中无法读取独立伪终端，沿用模拟凭据在沙箱外复跑通过。宿主仅离线构建合成样本，Store 签名均在隔离环境中完成。每次平台捕获生成独立的随机探针，便于核实后续迁移中的实际下载。

独立通过工作区依赖检查、GHCR 客户端 106 项、Nix 包装器 38 项、SSH 和 Fish 模拟、隔离 Store 三次重复部署、两台主机与内存模式的代理策略求值、模拟 DNS 生命周期、ShellCheck、nixfmt 和改动 Rust 文件的格式检查。公共仓的本机 actionlint 仅忽略不识别 `queue: max` 的诊断。实施者在 `cee6313` 另通过完整 Nix 回环（含压力测试）、默认及测试配置各 229 项、Loom 7 项、工具仓 Node 92 项、Clippy 和文档测试。两版本机 nightly 的全仓格式检查仍报 6 处已有的 `cfg` 导入空行差异，须由 [12](12-release.md) 用 stable 复核。

本工单验收本地源码集成。原生工具、公共工作流和私有 `flake.nix` 均指向 v14.0.0。工具 `release-manifest.json` 和私有 `flake.lock` 仍为 v13.0.4，待 [12](12-release.md) 用真实发行资产、摘要及标签更新并复核。新版 `NIXCACHE_GHCR_ROLLOUT` 未设置时默认 `enabled`。[13](13-production-cutover.md) 须先关闭旧入口、排空旧任务并显式控制新版调度，再按迁移顺序接入真实配置，在对应的 Linux 和 macOS Runner 完整验收。此次未推送、访问真实凭据或云端，也未切换生产服务。
