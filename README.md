# nixcache-oci

`nixcache` 在构建期间将签名归档直接上传至 GHCR。Rust Worker 通过 Cloudflare D1 管理可读的生产索引、引用关系与保留期限。个人设备通过[本地代理](docs/operations.md#个人设备)读取私有缓存和官方上游，CI 按任务临时启动代理。

Nix 项目可直接使用[发行包、Home Manager 用户服务和首次部署入口](nix/README.md)。

## 构建和安装

GitHub 工作流可用 [`actions/install`](actions/install/action.yml) 安装预编译的 `nixcache`。本地从源码安装时，在本仓库根目录使用 Rust `stable` 和 Cargo。

```fish
cargo install --locked --path crates/nixcache
and nixcache --help
```

## 从一次构建开始

在具备写包权限的受信环境中初始化新缓存。将仓库名替换成实际目标，按[操作手册](docs/operations.md#初始化缓存包)核实包权限。

```fish
set -gx NIXCACHE_REPO owner/repo
nixcache init
```

工具自动追加 `/nix-cache`。所有平台读写同一个包 `ghcr.io/owner/repo/nix-cache`。新缓存先执行一次 `nixcache init`。初始化需要写包权限，无需安装 Nix 或提供签名密钥。首次只写固定空标记，重复执行只校验。确认包为 Private 且 GHCR 拒绝匿名拉取后才允许上传私有内容。

[升级时](docs/operations.md#从旧版切换)优先迁移 D1 元数据，保留可复用的 GHCR 归档。只有明确要求销毁整个缓存包时才单独预览并确认删除。`init` 不会清空已有缓存。

[个人设备](docs/operations.md#个人设备)设置 `NIXCACHE_REPO`、`NIXCACHE_METADATA_URL` 和 `NIXCACHE_PUBLIC_KEY` 后，运行 `nixcache auth login` 验证并保存本机 Worker 只读令牌和 GHCR 只读 PAT。运行 `nixcache proxy --personal --trusted-key "$NIXCACHE_PUBLIC_KEY" --segments memory` 启动前台代理。默认地址为 `http://127.0.0.1:37515`。客户端需配置信任的缓存公钥和本地 netrc。

## 工作流

调用方在受信 CI 里[登记目标并启动代理](docs/operations.md#登记-ci-构建通知)，再调用 Nix 构建。同一 Runner 上的多个配置共用 Nix store 中的依赖。[构建期间发布](crates/nixcache-worker/README.md#在构建期间发布)的产物可以立即被其他平台复用。收尾时只为有效回执冻结验收快照。轻量验收恢复各平台探针并校验新上传的运行时归档，完整验收还会恢复成功根产物的运行时闭包。首次冻结后 24 小时内可按原范围只读重试。

| Action | 职责 |
| --- | --- |
| [install](actions/install/action.yml) | 按发行清单校验并复用 `nixcache`，缺失或不匹配时下载 |
| [worker](actions/worker/action.yml) | [预检并部署](docs/operations.md#部署元数据服务)固定版本的 Worker，核对独立 D1、维护标记与迁移 |
| [backup](actions/backup/action.yml) | 以独立 OIDC 身份备份已发布的元数据，上传 30 天加密附件 |
| [init](actions/init/action.yml) | 在独立工作流中建立空标记，核对包的私有性及匿名拉取权限 |
| [proxy](actions/proxy/action.yml) | 启停 Runner 上的回环代理，按需启用后台上传，构建后排空通知 |
| [capture](actions/capture/action.yml) | 排空本轮代理的通知，按已登记的目标补漏并保存加密回执 |
| [finish](actions/finish/action.yml) | 关闭发布授权，核对各平台回执并统一续期 |
| [freeze](actions/freeze/action.yml) | 冻结实际构建轮次、有效回执及验收级别，重试时只恢复原快照 |
| [verify](actions/verify/action.yml) | 按原快照只读验收，展示各阶段耗时和下载量 |
| [gc](actions/gc/action.yml) | 按最近一次成功发布时间回收过期数据 |
| [report](actions/report/action.yml) | 汇总实际上传量，盘点 GHCR 存储，分别报告 Cloudflare 账户和项目用量 |

工作流使用 `ZihanType/nixcache-oci/actions/<名称>@v12.0.1`，例如 `ZihanType/nixcache-oci/actions/install@v12.0.1`。详见[发布与验收](docs/operations.md#发布与验收)、[发行说明](docs/releases.md)。

## 历史查询

```fish
nixcache report overview --days 14 --html cache.html
```

总览通过已登录的 GitHub CLI 读取工作流附件。按运行、尝试和平台对照[构建复用、收尾耗时与免费额度](docs/operations.md#构建观测与免费额度)。单独查询 `uploads`、`reuse` 和 `retention` 只需 GitHub 侧的访问权限和相应的附件密钥。加 `--json` 可输出汇总数据。配置、数据范围和失败处理见[历史报告](docs/operations.md#历史报告)。

## 本地验证

[元数据 Worker 的本地验证](crates/nixcache-worker/README.md#验证本地读取)使用真实的 Rust Wasm、Cloudflare Vite 插件、cf 和隔离的本地 D1。测试按次生成签发密钥，无需远端资源。先按上述步骤在本工作树构建 Worker 并安装锁定的 Node 依赖。主入口 `bash test/test-e2e.sh` 编译隔离的原生测试工具，也可用 `NIXCACHE_BIN` 指定其绝对路径。它逐项启动本地 Worker，配合回环 GHCR、Packages 和独立空 Store 核对真实 Nix 复制、验签、回收及恢复。

```fish
python3 test/test-workspace-deps.py
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo nextest run --locked -p nixcache-ghcr
cargo nextest run --locked --workspace
cargo test --locked --workspace --doc
env RUSTFLAGS="--cfg nixcache_loom" cargo nextest run --locked -p nixcache-ghcr --features loom --test token_loom
node --test test/*.test.mjs
node test/worker-preflight.mjs
bash test/test-e2e.sh
```

主入口识别本项目 Home Manager 提供的 `nix` 包装器，自动使用它配置的原生 Nix，避免构建前刷新个人代理。使用其他包装器或单独运行测试时，将未包装的 `nix` 所在目录放在测试进程的 PATH 首位。以下命令适用于本项目的包装器。

```fish
cargo build --locked -p nixcache --features test-ghcr
and set target (cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
and set native_nix (nix eval --offline --impure --raw --expr 'builtins.getEnv "NIXCACHE_REAL_NIX"')
and test -x "$native_nix"
and env PATH=(dirname "$native_nix")":$PATH" NIXCACHE_BIN="$target/debug/nixcache" node test/recovery.mjs
```

Loom 并发测试使用项目专用的 `nixcache_loom`，避免影响 Tokio 的网络模块。代理递归查询和端到端测试需要真实的 Nix。端到端测试用 Node.js 和仅连接回环地址的测试工具模拟 GHCR 与 Packages API，生成临时密钥，覆盖多平台发布、共享归档、续期、回收、签名下载和整包删除。无需 Docker。生产工具拒绝测试端口。

另用 [本机暖构建对照](docs/local-benchmark.md)比较 v12.0.1 与当前版本。通过 `bash test/test-e2e.sh --benchmark` 运行 100 至 10,000 条路径、三种变化和四档延迟，保存可续跑的私有证据。

[云端元数据基准](docs/cloud-benchmark.md)使用独立的临时 Worker、D1 和 Linux Actions 身份。分开核对真实 CPU、请求、D1、追踪及观测参考量，归档和官方缓存仍走回环。

主入口包含[冷构建隔离演练](test/cold.mjs)。按上例准备好 `NIXCACHE_BIN` 和原生 Nix 后可用 `node test/cold.mjs` 单独复测。演练固定同一临时 Git 提交与锁文件，分轮创建签名密钥、作业身份、Worker、空 D1 和独立 Store。离线官方签名样例和外部文件缓存提供可重现的构建输入。每轮都通过另一个空 Store 复制验签，按原回执冻结快照并完整验收。

- **B 完全冷启动**只连接本轮初始化的回环私有包。构建前确认没有旧路径或索引命中，拒绝读取另一轮的回执。
- **A 元数据重建**仅允许按正文摘要和对应受控标签读取模拟生产源。临时写入层分别固定正文与清单的来源，核对两者均有、只缺清单、只缺正文及两者均缺的情况。摘要检查与来源记录覆盖发布、跨 Store 下载和只读验收。来源失效即报错。

演练不会访问真实 GHCR、创建云资源或发放生产设备令牌。结果仅用于验证[隔离边界](docs/adr/0036-benchmark-cloud-metadata-before-production.md)，真实双平台构建与免费额度仍须另行实测。

单独核对缓存包初始化、匿名拉取和原名重建无需 Nix。以下命令只操作回环模拟包。

```fish
cargo build --locked -p nixcache --features test-ghcr
and set target (cargo metadata --no-deps --format-version=1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
and python3 test/cache-e2e.py "$target/debug/nixcache" --package-only
```

术语见 [GLOSSARY.md](GLOSSARY.md)。[元数据存储](docs/adr/0028-store-cache-metadata-in-d1.md)和[构建期间发布](docs/adr/0029-publish-ready-outputs-during-build.md)记录了数据格式和入口的取舍。性能测量和预热实验见[v6 重构与验收](docs/refactoring.md)。
