Status: ready-for-agent
Blocked by: 07
Resolution: resolved
Resolved on: 2026-12-30

# 在 public-nix-ci 切换 Action 和原生命令

在 `public-nix-ci` 仓库完成。按[配套迁移](../../../docs/adr/0040-explicit-inputs.md#配套迁移)同时核对复合 Action 和直接执行的命令。切换时避免旧运行的发布或修复材料由新版接续处理。

## 验收条件

- 核对构建、初始化、回收、报告、重建和修复工作流的全部引用。统一更新 Action 标签、原生版本断言和 `nix-cache/README.md`。覆盖 `nix-cache/tests/` 中的 workflow-bootstrap、private-inputs、rebuild 和 repair 测试。
- `.github/workflows/repair-nix-cache.yml` 和 `nix-cache/reverify.mjs` 直接执行 `snapshot repair` 及其 `--claim-retry` 分支。`--diagnostics` 是原验收证据输入。验证多次领取各自的诊断在清理临时目录前已独立保存，标准输出仍可解析为 JSON。无附件密钥的作业按原权限运行。
- 验证 `nix-cache/publication.mjs` 的步骤判定。附带诊断交付告警不影响有效回执参与发布。成功后的诊断与平台构建日志、构建失败诊断和修复材料分别处理。真实的构建、捕获和发布失败仍须正确返回。
- 核对 Linux 和 Apple Silicon 工具实际启动、构建及缓存验收，记录各平台的结果。未取得 Runner 时明确标为待验证。

## Comments

[公共仓库提交](https://github.com/ZihanType/public-nix-ci/commit/81ae456813af5d9dcd0abfb41391aeb332af08e8)将六个工作流的 19 处 Action 引用固定到 `v17.0.0`。使用已核对摘要的原生工具运行全部 86 项测试，覆盖多次领取、独立密封、旧版证据、诊断上传告警和有效回执判定。静态检查仅排除本机 actionlint 无法识别的现有 `concurrency.queue` 键。

[首次尝试](https://github.com/ZihanType/public-nix-ci/actions/runs/52716422378/attempts/1)通过生产索引与账本只读检查、Linux 构建和该平台的验收。前两次均因托管机器容量不足未获 macOS Runner。[第三次尝试](https://github.com/ZihanType/public-nix-ci/actions/runs/52716422378/attempts/3)沿用 Linux 回执，在 [Apple Silicon](https://github.com/ZihanType/public-nix-ci/actions/runs/52716422378/job/163175839655) 上通过签名校验、原生启动、全部配置构建和回执交付。

[统一发布](https://github.com/ZihanType/public-nix-ci/actions/runs/52716422378/job/163178413649)与[全平台完整验收](https://github.com/ZihanType/public-nix-ci/actions/runs/52716422378/job/163179480100)已通过。[修复与复验领取工作流](https://github.com/ZihanType/public-nix-ci/actions/runs/52726672215)和[耗时汇总](https://github.com/ZihanType/public-nix-ci/actions/runs/52726672076)成功，已恢复调度并回读确认。
