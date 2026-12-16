# Coding Guidelines and Instructions for Agents

**IMPORTANT:** Always use Simplified Chinese (简体中文) when communicating and providing explanations.

## Rust 规范要求

- **目录结构与模块系统**: 
    - **禁止使用 `mod.rs`**: 严格遵循 Rust Edition 2018 推荐的目录结构（即项目应使用 `name.rs` 配合 `name/` 文件夹的形式，而非 `name/mod.rs`）。
- **版本与特性**:
    - 本项目采用 **Rust Edition 2024** 和 **Rust 1.90+**。
    - 在编写代码时，请充分利用新特性并严格遵循 Edition 的相关要求。

## 代码质量要求

- **质量与测试**: 注重代码质量、可测试性和测试覆盖。
- **编码规范**:
    - **禁止长路径**: 禁止在代码中使用全限定命名空间（尤其是以 `crate::` 开头的路径）超过 15 个字符。必须通过 `use` 语句导入后再调用。
    - **合并相同前缀的use语句**: 当有多个`use`语句具有相同前缀时，应合并为一条`use`语句，例如：
    ```rust
    //Bad
    use crate::nix::build;
    use crate::nix::store;
    use crate::nix::path;
    use crate::nix::refpath;
    //Good
    use crate::nix::{
        build,
        store,
        path,
        refpath,
    };
    ```
    - **cfg属性分组与换行隔离**: 所有 `#[cfg(...)]` 内的条件相同的use语句必须放在一起，并且与其他不同条件或不带 `cfg` 的use语句显式使用空行分隔。
    - **禁止在use嵌套导入内使用cfg**: 禁止在 `use {...}` 的 `{...}` 内部使用 `#[cfg(...)]`。

### 核心规则
- **优先使用 npins**：除非有极特殊理由，否则所有外部 Git 仓库、Nix Channels、PyPi 包或 Tarball 依赖都应通过 `npins` 管理。
- **强制阅读文档**：在任何涉及 `npins` 的操作（添加、更新、维护、代码引入）之前，必须阅读并遵循以下文档：
    - [npins CLI 详细文档](docs/npins/cli.md)：了解如何使用命令行工具管理依赖。
    - [npins 产物使用指南](docs/npins/usage.md)：了解如何在 Nix 代码中正确引用和覆盖依赖。
    - [项目测试指南](docs/npins/testing.md)：了解如何编写和运行静态检查及 VM 测试。

## 开发工作流

### 添加新依赖
1. 确认依赖类型（GitHub, Git, PyPi 等）。
2. 使用 `npins add <type> ...` 命令添加。
3. 检查 `npins/sources.json` 是否已正确更新。
4. 在 Nix 代码中通过 `import <npins-path>` 引入。

### 更新依赖
1. 定期运行 `npins update` 保持依赖项最新。
2. 运行 `npins verify` 确保哈希值正确。

### 调试与覆盖
- 如果需要修改依赖项代码进行调试，请利用 `NPINS_OVERRIDE_<NAME>` 环境变量切换到本地路径，切勿直接修改 `sources.json` 中的哈希值指向不稳定的版本。

## 代码提交流程
- **提交 `sources.json`**：确保 `npins/sources.json` 的更改随代码一同提交。
- **不要提交 `default.nix` 修改**：该文件由工具自动生成，不应手动修改。

## 验证方式

本机可执行 Rust 的格式化、Clippy、测试和构建。Nix、VM 和其他平台的验证在 GitHub Actions 执行。

允许推送临时分支和临时提交，在临时分支运行 CI。验证成功后，先把全部临时提交合并为一份完整改动，再按独立目的拆分为可单独审查、验证和回退的原子提交。每项功能与对应的测试和文档一同提交。确认最终文件树与通过验证的版本一致后，将全部正式提交推送到 main 并清理临时分支。相关测试方法见 [项目测试指南](docs/npins/testing.md)。

## 代码编辑最佳实践

使用局部代码编辑工具（如 `replace_file_content`）修改文件时，必须严格遵守以下规范以避免引入意外格式变动（如多余空行或被删空行）：

1. **整行对齐（Full-line Context Matching）**：
   - 匹配代码时应包含完整的上下代码行作为定位锚点，确保 `TargetContent` 与 `ReplacementContent` 的首尾行边界严密契合。
2. **严防首尾悬挂换行符（Trailing/Leading Newlines）**：
   - 仔细核对待替换片段的首尾换行，避免因末尾多出 `\n` 与原文件保留的换行拼接而意外产生空行。
3. **严格禁止无意义的空行增删**：
   - 严禁随意在 `import`/`use` 语句、结构体字段、函数大括号前后增删空行。

## Agent skills

### Issue tracker

规格和工单以本地 Markdown 文件保存在 `.scratch/<feature>/`，详见 `docs/agents/issue-tracker.md`。

### Triage labels

普通工单的 `Status` 使用五个默认分诊标签，详见 `docs/agents/triage-labels.md`。

### Domain docs

Nix 二进制缓存采用单一上下文（single-context），共用根目录的 `GLOSSARY.md` 和 `docs/adr/`，详见 `docs/agents/domain.md`。
