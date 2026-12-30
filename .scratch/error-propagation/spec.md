Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-30

# 统一错误传播与诊断

按 [ADR 0043](../../docs/adr/0043-error-propagation.md) 让调用方只处理有业务含义的错误区别，排查时能还原每次失败经过的调用点。保留 [ADR 0041](../../docs/adr/0041-typed-values-and-errors.md#错误与诊断) 对原始来源、失败列表和诊断可见性的约束。设计已确认，实施和验收进度以分项工单为准。

## 迁移顺序

每个阶段保持可编译、可测试。先在工具仓库按依赖顺序完成三个 crate 的迁移和配套 Action，再按[验证与发布顺序](../../docs/releases.md#验证与发布顺序)发行。使用方只切换到已验证的完整稳定标签。

1. [建立 error2 传播测试](issues/01-propagation.md)
2. [迁移 nixcache-core 的解析与业务错误](issues/02-core.md)
3. [迁移 nixcache-ghcr 的传输与协议错误](issues/03-ghcr.md)
4. [合并 nixcache 的重复错误并保留命令行为](issues/04-application.md)
5. [逐项记录失败，分开保存业务证据和传播链](issues/05-diagnostics.md)
6. [交付重试或降级后成功的加密诊断](issues/06-actions.md)
7. [完成 CI 检查与工具发行](issues/07-release.md)
8. [在 public-nix-ci 切换 Action 和原生命令](issues/08-public-ci.md)
9. [在 nix-configs 切换本地代理与部署工具](issues/09-nix-configs.md)

## 整体验收

- 同一业务错误在不同位置发生时可区分调用点。对重试、停止写入、保留部分报告和复核资格的判断只依赖类型与结构化证据。验证合并效果时列出移除的重复包装和保留独立枚举的调用方依据，类型数量不设硬指标。
- 本地和加密诊断逐项保留来源、传播位置及已知上下文。公开 CI 只展示明确允许的内容。正常未命中、重试成功、改用备用方式后成功和最终失败分别验证。用合成数据和模拟凭据测试私有信息的可见范围。
- 按[工具与 Action 分工](../../docs/adr/0004-own-cache-operations-and-actions.md)和[配套迁移](../../docs/adr/0040-explicit-inputs.md#配套迁移)分别验证和提交三个仓库的改动，遵循各仓库的推送规则。核实公共工作流、临时代理和常驻代理使用同一工具发行版。
- 项目自有诊断格式随读写方一起更新。发布计划、验收诊断和修复材料由同版工具产生和处理。生产索引、上传时间账本和归档格式保持不变，本次迁移无需重建缓存。

## Comments

九项工单均通过验收。错误合并与保留依据见[核心类型](issues/02-core.md)、[传输协议](issues/03-ghcr.md)和[命令入口](issues/04-application.md)。[命令输出宏](../../crates/nixcache-core/src/output.rs)集中定义追踪目标，命令结果、公开提示与私有诊断分别核对。跨类型转换必须在调用点选择上下文。

[稳定发行](issues/07-release.md)、[双平台完整验收](issues/08-public-ci.md)和[本地代理配置验证](issues/09-nix-configs.md)使用同一工具版本 `v17.0.0`。生产缓存沿用原有索引、账本和归档。私有配置已在本地验证并提交，未推送或切换本机服务。
