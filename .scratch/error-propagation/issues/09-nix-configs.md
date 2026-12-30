Status: ready-for-agent
Blocked by: 08

# 在 nix-configs 切换本地代理与部署工具

在 `nix-configs` 仓库完成。遵循该仓库的 `AGENTS.md` 与 `docs/local-cache.md`。临时代理与常驻代理共用[工具发行版](../../../docs/releases.md#验证与发布顺序)。

## 验收条件

- 更新 `flake.nix` 中的完整稳定标签。`flake.lock` 仅更新 `nixcache-oci` 节点，核实锁定提交等于标签指向的发行清单提交，与公共工作流同版。
- 同步 `modules/tests/local-cache.nix`、`modules/tests/fixtures/cache-deploy-repeat.py` 和 `docs/local-cache.md`。核对 `--version`、`--help` 的标准输出和失败退出码。验证部署重跑、两类代理读取和完整性故障停止行为。
- 私有工作流继续只负责派发，监听器通过公共运行结论与调度恢复标记判断结果。验证本地构建与测试后，在该仓库单独提交，遵循其本地提交和推送约定。
