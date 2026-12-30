Status: ready-for-agent
Blocked by: 07

# 在 public-nix-ci 切换 Action 和原生命令

在 `public-nix-ci` 仓库完成。按[配套迁移](../../../docs/adr/0040-explicit-inputs.md#配套迁移)同时核对复合 Action 和直接执行的命令。切换时避免旧运行的发布或修复材料由新版接续处理。

## 验收条件

- 核对构建、初始化、回收、报告、重建和修复工作流的全部引用。统一更新 Action 标签、原生版本断言和 `nix-cache/README.md`。覆盖 `nix-cache/tests/` 中的 workflow-bootstrap、private-inputs、rebuild 和 repair 测试。
- `.github/workflows/repair-nix-cache.yml` 和 `nix-cache/reverify.mjs` 直接执行 `snapshot repair` 及其 `--claim-retry` 分支。`--diagnostics` 是原验收证据输入。验证多次领取各自的诊断在清理临时目录前已独立保存，标准输出仍可解析为 JSON。无附件密钥的作业按原权限运行。
- 验证 `nix-cache/publication.mjs` 的步骤判定。附带诊断交付告警不影响有效回执参与发布。成功后的诊断与平台构建日志、构建失败诊断和修复材料分别处理。真实的构建、捕获和发布失败仍须正确返回。
- 核对 Linux 和 Apple Silicon 工具实际启动、构建及缓存验收，记录各平台的结果。未取得 Runner 时明确标为待验证。
