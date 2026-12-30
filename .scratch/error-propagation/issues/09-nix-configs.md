Status: ready-for-agent
Blocked by: 08
Resolution: resolved
Resolved on: 2026-12-30

# 在 nix-configs 切换本地代理与部署工具

在 `nix-configs` 仓库完成。遵循该仓库的 `AGENTS.md` 与 `docs/local-cache.md`。临时代理与常驻代理共用[工具发行版](../../../docs/releases.md#验证与发布顺序)。

## 验收条件

- 更新 `flake.nix` 中的完整稳定标签。`flake.lock` 仅更新 `nixcache-oci` 节点，核实锁定提交等于标签指向的发行清单提交，与公共工作流同版。
- 同步 `modules/tests/local-cache.nix`、`modules/tests/fixtures/cache-deploy-repeat.py` 和 `docs/local-cache.md`。核对 `--version`、`--help` 的标准输出和失败退出码。验证部署重跑、两类代理读取和完整性故障停止行为。
- 私有工作流继续只负责派发，监听器通过公共运行结论与调度恢复标记判断结果。验证本地构建与测试后，在该仓库单独提交，遵循其本地提交和推送约定。

## Comments

私有配置的临时代理和常驻服务共用 `v17.0.0`。逐节点比对锁文件，只有 `nixcache-oci` 更新，锁定提交与[发行清单提交](https://github.com/ZihanType/nixcache-oci/commit/f04d5998c6c2cc7ca69b4deec2562126996ec5cf)一致。

本机通过 `checks.x86_64-linux.local-cache`、格式检查、Ruff 和 ShellCheck。使用真实发行件核对版本、帮助、缺少密钥时的退出码和公开提示与私有位置的分离。隔离测试覆盖两种代理的读取、部署失败后重跑和退出 65 时阻止切换。没有替换本机正在运行的服务。

私有派发和监听方式不变。按该仓库约定只在本地提交。公共验收通过手动派发运行，使用远端已有的私有输入。
