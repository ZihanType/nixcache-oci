# Nix 构建和测试指南

在仓库根目录运行以下命令。维护者更新依赖时先按 [README](../README.md#更新-nix-依赖) 生成两份锁文件。日常验证应直接使用已提交的版本。

## 检查两种入口

```fish
bash test/test-nix-lock.sh
```

脚本在空的 `NIX_PATH` 下检查根项目和独立示例的 Flake 输出，禁止更新锁文件。它还会关闭传统入口的 Flakes 功能，对比当前平台两个软件包的构建计划，并确认传统示例能求值。这一步不会编译工具。

源码构建要求 `pkgs` 提供 `default.nix` 指定的 Rust 工具链，显式传入的 `pkgs` 也一样。更新 nixpkgs 后，如果该工具链已移除，请同步升级 `default.nix` 和 CI 工作流中的 Rust 版本。脚本会核对两边的补丁版本。

## 构建软件包

启用 Flakes 的环境可以分别构建源码包和发行版预编译包。单文件工具首次发行前，`nixcache-bin` 会提示并使用当前源码。

```fish
nix build --no-update-lock-file --no-link .#nixcache
nix build --no-update-lock-file --no-link .#nixcache-bin
```

CI 在确认两种入口的构建计划一致后，关闭 Flakes，通过传统入口构建源码包，并从构建结果中运行 `nixcache --version`。传统入口默认读取根锁，调用方也可向 `default.nix` 显式传入自己的 `pkgs`。

```fish
set package (nix-build --option experimental-features '' default.nix -A nixcache --no-out-link)
and "$package/bin/nixcache" --version
nix-build examples/legacy/default.nix -A nixcache-test --no-out-link
```
