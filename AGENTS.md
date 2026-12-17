# Coding Guidelines and Instructions for Agents

**IMPORTANT:** Always use Simplified Chinese (简体中文) when communicating and providing explanations.

## Rust 规范要求

- **目录结构与模块系统**: 
    - **禁止使用 `mod.rs`**: 严格遵循 Rust Edition 2018 推荐的目录结构（即项目应使用 `name.rs` 配合 `name/` 文件夹的形式，而非 `name/mod.rs`）。
- **版本与特性**:
    - 本项目采用 **Rust Edition 2024**。工作流和 Nix 源码构建使用双方都能提供的最新稳定版 Rust，精确到补丁版本。升级时运行 `bash test/test-nix-lock.sh`。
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

## Rust 依赖管理

- 依赖统一在根 `Cargo.toml` 的 `[workspace.dependencies]` 中声明版本或路径。每项都设置 `default-features = false`，根清单不启用功能。
- 成员使用 `依赖名 = { workspace = true }` 继承依赖，按需补充 `features` 和 `optional`。同一规则适用于开发、构建和平台专用依赖。
- 更新时同步维护 `Cargo.lock`，运行 `python3 test/test-workspace-deps.py`。分别编译原生 `nixcache` 和 Wasm Worker，单独运行 `cargo test --locked -p nixcache-ghcr`，避免工作区合并功能后掩盖单个成员缺少的功能。

## Nix 依赖管理

- 在 `flake.nix` 中声明依赖，由 Nix 生成并维护 `flake.lock`。根项目和 `examples/flake` 各自锁定 `github:NixOS/nixpkgs?ref=nixos-unstable`。
- 传统入口支持调用方传入 `pkgs`，默认通过 `nix/nixpkgs.nix` 读取根锁文件。保留未启用 Flakes 时的 `nix-build` 用法。
- 按 [README 的更新步骤](README.md#更新-nix-依赖)手动更新和审阅两份锁文件，一起提交相关变动。临时调试可以使用 `--override-input nixpkgs path:/本地目录`。
- 修改 Nix 入口或锁文件时，按 [Nix 构建和测试指南](docs/nix-testing.md) 检查 Flake、传统入口和示例。

## 验证方式

本机可执行 Rust 的格式化、Clippy、测试和构建。Nix、VM 和其他平台的验证在 GitHub Actions 执行。

允许推送临时分支和临时提交，在临时分支运行 CI。验证成功后，先把全部临时提交合并为一份完整改动，再按独立目的拆分为可单独审查、验证和回退的原子提交。每项功能与对应的测试和文档一同提交。确认最终文件树与通过验证的版本一致后，将全部正式提交推送到 main 并清理临时分支。相关测试方法见 [项目测试指南](docs/nix-testing.md)。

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
