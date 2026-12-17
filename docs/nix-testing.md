# Nix 构建和测试指南

在仓库根目录运行以下命令。维护者更新依赖时先按 [README](../README.md#更新-nix-依赖) 生成两份锁文件。日常验证应直接使用已提交的版本。

## 检查两种入口

```fish
bash test/test-nix-lock.sh
```

脚本在空的 `NIX_PATH` 下检查根项目和独立示例的 Flake 输出，禁止更新锁文件。它还会关闭传统入口的 Flakes 功能，对比当前平台四个软件包的构建计划，并确认传统示例能求值。这一步不会编译工具或启动虚拟机。

源码构建要求 `pkgs` 提供 `default.nix` 指定的 Rust 工具链，显式传入的 `pkgs` 也一样。更新 nixpkgs 后，如果该工具链已移除，请同步升级 `default.nix` 和 CI 工作流中的 Rust 版本。脚本会核对两边的补丁版本。

## 构建软件包

启用 Flakes 的环境可以分别构建源码包和发行版预编译包。

```fish
nix build --no-update-lock-file --no-link .#cache-builder .#cache-proxy
nix build --no-update-lock-file --no-link .#cache-builder-bin .#cache-proxy-bin
```

未启用 Flakes 时，下面的命令直接读取根锁。调用方也可向 `default.nix` 显式传入自己的 `pkgs`。

```fish
nix-build default.nix -A cache-builder -A cache-proxy --no-out-link
nix-build examples/legacy/default.nix -A nixcache-test --no-out-link
```

## 验证 NixOS 模块

在 Linux 上先跑静态检查，再在支持虚拟化的机器上运行 VM 测试。

```fish
nix-build default.nix -A tests.static --no-out-link
nix-build default.nix -A tests.vmtest --no-out-link
```

静态检查通过 `nixos/lib/eval-config.nix` 分别求值模块默认配置、启用代理和关闭签名校验的配置，验证服务环境、端口及 Nix 信任设置。增加模块选项时，在 [static.nix](../nix/tests/static.nix) 中补充对应断言。

[vmtest.nix](../nix/tests/vmtest.nix) 使用 `pkgs.testers.nixosTest` 启动虚拟机，等待代理服务就绪，检查端口、`/nix-cache-info` 响应和缓存目录。需要交互调试时可以启动测试驱动。

```fish
nix-build default.nix -A tests.vmtest.driver
./result/bin/nixos-test-driver
```

在驱动的 Python 控制台中执行 `start_all()`，然后执行 `machine.shell()` 进入测试机。
