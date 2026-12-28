# nixcache-oci

`nixcache` 在构建期间将签名归档直接上传至 GHCR。只读代理、`list` 和 `metadata` 从 GHCR 的[生产清单](docs/adr/0038-return-to-ghcr-publication.md)读取分片索引和上传时间账本。个人设备可通过本地代理读取私有缓存和官方上游，CI 按任务临时启动代理。

本页的 GHCR 统一发布和静默读取功能以当前源码为准。正式部署要等工具、Action 和 [Nix 入口](nix/README.md)同步切换。[本地验证](#本地验证)使用模拟凭据与回环 GHCR。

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

工具自动追加 `/nix-cache`。所有平台读写同一个包 `ghcr.io/owner/repo/nix-cache`。新缓存先执行一次 `nixcache init`。初始化需要写包权限，无需安装 Nix 或提供签名密钥。先写固定空标记，核实包为 Private、GHCR 拒绝匿名拉取且包内只有该标记后，创建空索引和账本。重复执行只校验，任一层缺失或损坏都不会重建。

新版私有包的索引格式升级和可变元数据意外丢失都可在独立的 Linux 作业中运行 [`nixcache rebuild-index`](docs/operations.md#从路径清单重建索引)。只需受控路径清单、归档和独立信任配置。回读并下载探针验签通过后才恢复调度。

已有 D1 部署需先完成[迁移与验收](docs/adr/0038-return-to-ghcr-publication.md#首次切换)再切换代理。`init` 不会迁移元数据或清空已有缓存。

个人设备设置 `NIXCACHE_REPO` 和 `NIXCACHE_PUBLIC_KEY` 后，运行 `nixcache auth login` 验证并保存 GHCR 只读 PAT。运行 `nixcache proxy --personal --trusted-key "$NIXCACHE_PUBLIC_KEY" --segments memory` 启动前台代理。默认地址为 `http://127.0.0.1:37515`。客户端需配置信任的缓存公钥和本地 netrc。

代理默认跟随 `cache-index` 标签。要复验指定快照，给 `proxy` 增加 `--snapshot-digest sha256:…`，从 `/_status` 的 `snapshot_digest` 核对实际摘要。刷新时仍使用指定摘要。访问 `/private` 下的 Nix 缓存只查私有归档。

SSH 下给 `proxy --personal`、`auth status`、`metadata`、`list` 和 `artifact decrypt` 加 `--non-interactive`。无法确认可静默访问系统凭据时立即停止，详见[个人设备](docs/operations.md#个人设备)。

## 工作流

在受信 CI 里[并行启动代理和登记目标](docs/operations.md#登记-ci-构建通知)。同一平台的配置共用一次 Nix 构建和本机依赖。构建过程中，代理按实际派生核对每条输出，在后台准备并回读 GHCR 归档和路径清单。收尾时按登记范围补漏，再将平台回执加密交付。统一提交前，其他读者仍使用上一份生产索引。提交前取消不会发布或续期。

| Action | 职责 |
| --- | --- |
| [install](actions/install/action.yml) | 按发行清单校验并复用 `nixcache`，缺失或不匹配时下载 |
| [worker](actions/worker/action.yml) | [预检并部署](docs/operations.md#部署元数据服务)固定版本的 Worker，核对独立 D1、维护标记与迁移 |
| [backup](actions/backup/action.yml) | 以独立 OIDC 身份备份已发布的元数据，上传 30 天加密附件 |
| [init](actions/init/action.yml) | 在独立工作流中建立空标记，核对包的私有性及匿名拉取权限后创建空快照 |
| [proxy](actions/proxy/action.yml) | 启停 Runner 上的回环代理，按需启用后台上传，构建后排空通知 |
| [capture](actions/capture/action.yml) | 排空本轮代理的通知，按已登记的目标补漏并保存加密回执 |
| [finish](actions/finish/action.yml) | 汇总有效回执并一次提交生产索引与账本，冻结验收范围。已提交的重试只读原快照 |
| [verify](actions/verify/action.yml) | 按原快照只读验收，展示各阶段耗时和下载量 |
| [gc](actions/gc/action.yml) | 按最近一次成功发布时间回收过期数据 |
| [report](actions/report/action.yml) | 汇总实际上传量，盘点 GHCR 存储，分别报告 Cloudflare 账户和项目用量 |

工作流仍固定 `v13.0.4`，该发行版不支持 `preload`、`ready` 和统一发布。切换前可在源码根目录用 `node --test test/proxy-session.test.mjs test/publication-actions.test.mjs` 验证本版操作。详见[发布与验收](docs/operations.md#发布与验收)、[发行说明](docs/releases.md)。

## 历史查询

```fish
nixcache report overview --days 14 --html cache.html
```

总览通过已登录的 GitHub CLI 读取工作流附件。按运行、尝试和平台对照[构建复用、收尾耗时与免费额度](docs/operations.md#构建观测与免费额度)。单独查询 `uploads`、`reuse` 和 `retention` 只需 GitHub 侧的访问权限和相应的附件密钥。加 `--json` 可输出汇总数据。配置、数据范围和失败处理见[历史报告](docs/operations.md#历史报告)。

## 本地验证

运行 `bash test/test-e2e.sh --publication` 单独核对统一发布及两级验收。测试在隔离 Store 中生成两份平台回执，核对增量验收只检查变化和探针、共享正文只下载一次、完整验收能发现旧清单缺失，以及切换生产入口和满 24 小时后的只读重试行为。

运行 `bash test/test-e2e.sh --personal` 单独核对个人代理。测试使用模拟系统凭据、独立伪终端、回环 GHCR 和动态端口，向空 Store 复制并验签。覆盖无交互拒绝、附件解密、指定快照、分段重试和跨进程续传。运行 `python3 nix/tests/cache-control.py` 测试 Nix 包装器。两个入口均不访问真实钥匙串。正式发行件按[本机验证候选清单](docs/releases.md#在-apple-silicon-本机验证候选清单)核对。

运行 `bash test/test-e2e.sh --ghcr-snapshot` 单独核对 GHCR 快照。该测试用本机原生 Nix 离线构建三个小型派生，在隔离 Store 中签名并上传到回环注册表。独立代理按摘要将归档复制到空 Store 验签，同时检查仅续期、分片变更、未提交内容不可见和损坏时拒绝读取。两个路径共享正文时会分别核对清单和代理返回的 narinfo，重压缩后还要从旧快照取回原版。无需启动 Worker 或提供真实凭据。

运行 `bash test/test-e2e.sh --rebuild` 在回环注册表删除全部生产索引、历史快照和账本。重建时隐藏 Nix 和原 Store，核对无标签版本、取消前上传、压缩选择、签名故障、官方递归引用、隔离范围、枚举中断和探针验签。

运行 `bash test/test-e2e.sh --isolation` 验证故障复核、清单补建、跨官方引用的传递隔离、受信补传和原快照一次复验。

运行 `bash test/test-e2e.sh --retention` 验证三天边界、跨平台共享正文、官方引用和相互引用的过期路径。回环注册表同时模拟历史快照、额外标签、分页异常、删除中断和重试，无需线上权限。

运行 `bash test/test-e2e.sh --publication` 单独验证统一发布。测试用临时签名密钥、隔离 Store 中的合成固定输出、两个平台身份和回环服务，核验完整回执、部分发布、跨尝试复用、绑定冲突、提交响应丢失及重试零写入。

运行 `bash test/test-e2e.sh --build`，在真实 Nix 构建中检查预加载与求值重叠、大小归档并发、通知授权和丢失、故障重试、补漏及平台回执。混合闭包用隔离 Store 还原官方签名样本，检查有证免传、缺证拒绝和私有父项可读性。主入口 `bash test/test-e2e.sh` 编译原生测试工具，也可用 `NIXCACHE_BIN` 指定其绝对路径。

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

单独核对缓存包初始化、匿名拉取和原名重建无需 Nix。以下命令只操作回环模拟包。

```fish
cargo build --locked -p nixcache --features test-ghcr
and set target (cargo metadata --no-deps --format-version=1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
and python3 test/cache-e2e.py "$target/debug/nixcache" --package-only
```

术语见 [GLOSSARY.md](GLOSSARY.md)。[元数据存储](docs/adr/0028-store-cache-metadata-in-d1.md)和[构建期间发布](docs/adr/0029-publish-ready-outputs-during-build.md)记录了数据格式和入口的取舍。性能测量和预热实验见[v6 重构与验收](docs/refactoring.md)。
