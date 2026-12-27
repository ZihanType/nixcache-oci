# nixcache-oci

将签名的 Nix 二进制缓存保存在 GitHub Container Registry。用 `nixcache` 捕获已有构建结果、发布索引和维护缓存。个人设备通过[本地代理](docs/operations.md#个人设备)读取私有缓存和官方上游，CI 按任务临时启动代理。

Nix 项目可直接使用[发行包、Home Manager 用户服务和首次部署入口](nix/README.md)。

## 构建和安装

GitHub 工作流可用 [`actions/install`](actions/install/action.yml) 安装预编译的 `nixcache`。本地从源码安装时，在本仓库根目录使用 Rust `stable` 和 Cargo。

```fish
cargo install --locked --path crates/nixcache
and nixcache --help
```

## 从一次构建开始

先配置 GitHub 凭据及一对 Nix 签名密钥，详见[操作手册](docs/operations.md)。在你要缓存的项目目录中运行以下 fish 命令，将 `.#my-package` 换成该项目的构建目标。请替换仓库名和密钥路径，选用有权写入的空缓存。`capture` 会上传真实数据。

```fish
set -gx NIXCACHE_REPO owner/repo
set -gx NIXCACHE_PUBLIC_KEY (string trim < /path/to/cache.pub)
set -gx NIXCACHE_REQUIRE_PRIVATE true

# 每个新缓存只需成功初始化一次。日常使用直接从构建开始。
nixcache init

nix build --no-link --json .#my-package > build.json
and nixcache capture --build-json build.json --signing-key-file /path/to/cache.sec --output-receipt receipt.json
and nixcache promote --receipt receipt.json
```

工具自动追加 `/nix-cache`。所有平台读写同一个包 `ghcr.io/owner/repo/nix-cache`。新缓存先执行一次 `nixcache init`。初始化需要写包权限，无需安装 Nix 或提供签名密钥。首次只写固定空标记，重复执行只校验。确认包为 Private 且 GHCR 拒绝匿名拉取后才允许上传私有内容。

只有缓存存储格式改变时，才按[操作手册](docs/operations.md#从旧版切换)清空旧包、原名重建。整包删除需要单独预览和确认，`init` 不会清空已有缓存。

[个人设备](docs/operations.md#个人设备)设置 `NIXCACHE_REPO`、`NIXCACHE_METADATA_URL` 和 `NIXCACHE_PUBLIC_KEY` 后，运行 `nixcache auth login` 验证并保存本机 Worker 只读令牌和 GHCR 只读 PAT。运行 `nixcache proxy --personal --trusted-key "$NIXCACHE_PUBLIC_KEY" --segments memory` 启动前台代理。默认地址为 `http://127.0.0.1:37515`。客户端需配置信任的缓存公钥和本地 netrc。

## 工作流

调用方选择构建目标并调用 Nix。同一 Runner 上的多个配置可交给同一次构建，共用 Nix store 中的依赖。受信 CI 可启用[构建期间发布](crates/nixcache-worker/README.md#在构建期间发布)。各平台构建结束后分别核对捕获集合与回执。只读验收任务按发布记录中的清单摘要和验收级别读取原快照。轻量验收验证各平台探针和新上传的运行时归档，完整验收还会恢复所有平台的运行时闭包。重跑验收不会再次发布。

| Action | 职责 |
| --- | --- |
| [install](actions/install/action.yml) | 按发行清单校验并复用 `nixcache`，缺失或不匹配时下载 |
| [init](actions/init/action.yml) | 在独立工作流中建立空标记，核对包的私有性及匿名拉取权限 |
| [proxy](actions/proxy/action.yml) | 启停 Runner 上的回环代理，按需启用后台上传，构建后排空通知 |
| [capture](actions/capture/action.yml) | 捕获构建结果或已有路径，上传并保存加密回执 |
| [promote](actions/promote/action.yml) | 校验所有回执，在同一清单提交全局索引和账本 |
| [verify](actions/verify/action.yml) | 按发布记录执行轻量或完整验收，展示各阶段耗时和下载量 |
| [gc](actions/gc/action.yml) | 按最近一次成功发布时间回收过期数据 |
| [report](actions/report/action.yml) | 汇总上传量或盘点 GHCR 占用 |

工作流使用 `ZihanType/nixcache-oci/actions/<名称>@v11.1.0`，例如 `ZihanType/nixcache-oci/actions/install@v11.1.0`。详见[发布与验收](docs/operations.md#发布与验收)、[发行说明](docs/releases.md)。

## 历史查询

```fish
nixcache report overview --days 14 --html cache.html
```

总览通过已登录的 GitHub CLI 读取工作流附件。单独查询 `uploads`、`reuse` 和 `retention` 只需 GitHub 侧的访问权限和相应的附件密钥。加 `--json` 可输出汇总数据。配置、数据范围和失败处理见[历史报告](docs/operations.md#历史报告)。

## 本地验证

[元数据 Worker 的本地验证](crates/nixcache-worker/README.md#验证本地读取)使用真实的 Rust Wasm、Cloudflare Vite 插件、cf 和隔离的本地 D1。测试按次生成签发密钥，无需远端资源。[单产物发布测试](crates/nixcache-worker/README.md#本地发布验证)另用回环 GHCR 和独立空 Store 核对真实 Nix 复制与验签。

```fish
python3 test/test-workspace-deps.py
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo nextest run --locked -p nixcache-ghcr
cargo nextest run --locked --workspace
cargo test --locked --workspace --doc
env RUSTFLAGS="--cfg nixcache_loom" cargo nextest run --locked -p nixcache-ghcr --features loom --test token_loom
node --test test/*.test.mjs
bash test/test-e2e.sh
```

Loom 并发测试使用项目专用的 `nixcache_loom`，避免影响 Tokio 的网络模块。代理递归查询和端到端测试需要真实的 Nix。端到端测试用 Node.js 和仅连接回环地址的测试工具模拟 GHCR 与 Packages API，生成临时密钥，覆盖多平台发布、共享归档、续期、回收、签名下载和整包删除。无需 Docker。生产工具拒绝测试端口。

单独核对缓存包初始化、匿名拉取和原名重建无需 Nix。以下命令只操作回环模拟包。

```fish
cargo build --locked -p nixcache --features test-ghcr
and set target (cargo metadata --no-deps --format-version=1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
and python3 test/cache-e2e.py "$target/debug/nixcache" --package-only
```

术语见 [GLOSSARY.md](GLOSSARY.md)。[全局索引](docs/adr/0011-publish-one-cache-across-platforms.md)和[捕获构建结果](docs/adr/0012-capture-explicit-build-results.md)记录了数据格式和入口的取舍。性能测量和预热实验见[v6 重构与验收](docs/refactoring.md)。
