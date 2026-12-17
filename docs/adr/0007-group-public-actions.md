# 将公开 Action 集中到 actions 目录并移除根入口

为减少根目录的条目并让调用方容易找到公开入口，12 个 Action 及其配套脚本统一放在 `actions/<名称>/`。旧路径的转发入口会让根目录保留同样多的目录，因此直接移除旧路径。

根 `action.yml` 重复维护了构建、签名和发布步骤，且缺少 `promote` 已支持的上传时间账本选项。移除根入口后，单机与多平台工作流都使用 `build` 生成构建回执，再由 `promote` 发布。代价是单机工作流也要传递回执，且失去仓库短路径调用和 [GitHub Marketplace 根入口](https://docs.github.com/en/actions/how-tos/create-and-publish-actions/publish-in-github-marketplace)。

已发布的工具发行版保留原有调用方式。升级时需同时调整路径和标签，详见[迁移说明](../releases.md#action-路径迁移)。
