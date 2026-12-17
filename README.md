# nixcache-oci

将签名的 Nix 二进制缓存保存在 GitHub Container Registry。用 `nixcache` 捕获已有构建结果、发布索引、启动本地代理和维护缓存。Cloudflare Worker 提供另一种读取入口。

> **v4.0.0 是不兼容升级。** 新格式不读取旧版缓存，也不会自动删除旧数据。准备升级时先阅读[切换步骤](docs/operations.md#从旧版切换)。仍在使用 v3.3.1 的用户请查看[对应版本文档](https://github.com/ZihanType/nixcache-oci/tree/v3.3.1)。

## 构建和安装

原生工具只有一个可执行文件。选择适合本机的构建方式即可。

| 环境 | 构建命令 | 查看帮助 |
| --- | --- | --- |
| 已启用 Flakes | `nix build .#nixcache` | `./result/bin/nixcache --help` |
| 传统 Nix | `nix-build -A nixcache` | `./result/bin/nixcache --help` |
| Rust 1.100.0 | `cargo build --locked --release -p nixcache` | `cargo run --locked --release -p nixcache -- --help` |

两种 Nix 入口均读取根 `flake.lock`。NixOS 模块保留 `services.nixcache-proxy` 配置名，启动命令改为 `nixcache proxy`。`nixcache-bin` 使用发行清单中的预编译工具。若开发分支尚无对应清单，则从源码构建。Apple Silicon 预编译工具在 Linux 上交叉编译，通过静态检查后发布，支持按发行标签[手动真机验证](docs/releases.md#手动验证-macos-发行标签)。旧包名和旧命令不再提供。

## 从一次构建开始

先配置 GitHub 凭据及一对 Nix 签名密钥，详见[操作手册](docs/operations.md)。下面以 fish 和已完成的 Nix 源码构建为例。请替换仓库名和密钥路径，选用有权写入的空缓存。`capture` 会上传真实数据。

```fish
set -gx PATH $PWD/result/bin $PATH
set -gx NIXCACHE_REPO owner/repo
set -gx NIXCACHE_PUBLIC_KEY (string trim < /path/to/cache.pub)
set -gx NIXCACHE_REQUIRE_PRIVATE true

nix build --no-link --json .#nixcache > build.json
and nixcache capture --build-json build.json --signing-key-file /path/to/cache.sec --output-receipt receipt.json
and nixcache promote --receipt receipt.json
```

工具自动追加 `/nix-cache`。所有平台读写同一个包 `ghcr.io/owner/repo/nix-cache`。首次捕获自动检查目标，必要时创建空缓存，无需独立初始化命令。使用公开包时去掉私有包要求，签名校验仍然生效。

在终端中运行 `nixcache proxy --repo owner/repo` 启动前台只读代理。默认地址为 `http://127.0.0.1:37515`。客户端需要信任你配置的 Nix 公钥。

## 工作流

调用方选择构建目标并调用 Nix。同一 Runner 上的多个配置可交给同一次构建，共用 Nix store 中的依赖。各平台分别捕获，在一个任务中统一发布，再从独立的文件缓存验证下载和签名。

| Action | 职责 |
| --- | --- |
| [install](actions/install/action.yml) | 下载当前平台的 `nixcache` 并校验 SHA-256 |
| [proxy](actions/proxy/action.yml) | 启动或停止 Runner 上的回环代理 |
| [capture](actions/capture/action.yml) | 捕获构建结果或已有路径，上传并保存回执 |
| [promote](actions/promote/action.yml) | 校验所有回执，提交全局索引和账本指针 |
| [verify](actions/verify/action.yml) | 下载并验证每个平台的探针或完整运行时闭包 |
| [gc](actions/gc/action.yml) | 按最近一次成功发布时间回收过期数据 |
| [report](actions/report/action.yml) | 汇总上传量或盘点 GHCR 占用 |
| [worker](actions/worker/action.yml) | 下载并校验通用 Wasm 核心，供使用方打包部署 |

工作流使用 `ZihanType/nixcache-oci/actions/<名称>@v4.0.0`，例如 `ZihanType/nixcache-oci/actions/install@v4.0.0`。移除根 Action、`build`、`setup`、`list` 和 `purge` 入口。条件查询仍可使用 `nixcache list`。详见[发布与验收](docs/operations.md#发布与验收)、[发行说明](docs/releases.md)和 [Worker 接入](crates/nixcache-worker/README.md)。

## 本地验证

```fish
python3 test/test-workspace-deps.py
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
env RUSTFLAGS="--cfg nixcache_loom" cargo test --locked -p nixcache-ghcr --features loom --test token_loom
node --test test/*.test.mjs
bash test/test-e2e.sh
bash test/test-nix-lock.sh
```

Loom 并发测试使用项目专用的 `nixcache_loom`，避免影响 Tokio 的网络模块。端到端测试使用真实 Nix、Node.js 和仅连接回环地址的测试工具，模拟 GHCR 与 Packages API。它会生成临时密钥，覆盖多平台发布、共享归档、续期、回收、签名下载和整包删除。无需 Docker。生产工具拒绝测试端口。其他测试见 [Nix 测试指南](docs/nix-testing.md)。

## 更新 Nix 依赖

根项目和独立 Flake 示例分别锁定 `github:NixOS/nixpkgs?ref=nixos-unstable`。传统示例使用根锁。更新时审阅两份锁文件，并核对 CI 与 Nix 的 Rust 版本。

```fish
nix flake update nixpkgs
nix flake update --flake ./examples/flake nixpkgs
bash test/test-nix-lock.sh
```

术语见 [GLOSSARY.md](GLOSSARY.md)。[全局索引](docs/adr/0011-publish-one-cache-across-platforms.md)和[捕获构建结果](docs/adr/0012-capture-explicit-build-results.md)记录了数据格式和入口的取舍。维护建议见[后续重构计划](docs/refactoring.md)。
