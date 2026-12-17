# 工具发行与消费

[查看 v3 操作手册](./operations.md)，了解回执升级、可信公钥、闭包验收、上传计量、存储盘点和 Worker 两种下载模式。


本 fork 编译和发布三个平台的 `nixcache-builder`、`nixcache-proxy`，以及通用 Worker Wasm 核心。使用方直接安装发行产物；私有读取认证、双平台网关和 Cloudflare 部署由使用方管理。

## 版本一致性

使用完整的发行版本标签，例如 `ZihanType/nixcache-oci/install@v3.3.1`。Action 默认读取同一标签内的 `nix/binaries.json`，清单包含产物地址、内容散列和实际构建源码提交。

`version` 输入只用于显式选择其他工具版本。工作目录中的通用 `VERSION` 环境变量和 `.nixcache-version` 不再静默覆盖 Action 的发行版。Rust 工具链使用 CI 与锁定的 nixpkgs 共同提供的最新稳定版，其他第三方 Action 使用维护中的大版本标签。

## Action 路径迁移

开发版的公开入口集中在 [actions/](../actions/)。`v3.3.1` 仍使用旧路径。等包含此次迁移的工具发行版发布后，再同时更换工作流中的路径和版本标签。跟随 `main` 的调用方需在迁移合入时更换路径。

| 调用方式 | 迁移前 | 迁移后 |
| --- | --- | --- |
| 外部工作流 | `ZihanType/nixcache-oci/gc@v3.3.1` | `ZihanType/nixcache-oci/actions/gc@<新版本标签>` |
| 本仓库检出后的工作流 | `./install` | `./actions/install` |
| 单机构建并发布 | `ZihanType/nixcache-oci@v3.3.1` | 依次调用 `actions/build` 和 `actions/promote` |

其余子 Action 也在名称前加 `actions/`。迁移无需改动生产索引、上传时间账本或 NAR。

旧根入口已移除。单机工作流把构建选项和签名私钥交给 `build`，两个步骤使用相同的目标仓库和可信公钥。`build` 将回执上传为工作流产物，`promote` 默认下载本轮名称匹配 `nixcache-receipt-*` 的全部回执。若同一工作流有多组独立发布，请分别下载各组回执，再用 `receipts-dir` 指向各自的目录，避免混合发布。

## GHCR 配置迁移

以下变更适用于开发版。固定使用 `v3.3.1` 的工作流可在升级时一起调整。已有 GHCR 包、索引和上传时间账本无需迁移。其他注册表中的数据不会自动转入 GHCR。

| 位置 | 升级时的操作 |
| --- | --- |
| CLI | 删除 `--registry` 和 `--registry-kind`，用 `--repo owner/repo` 指定目标 |
| Action | 删除 `with.registry` 和 `with.registry-kind`，保留 `repo` 和 GitHub 令牌 |
| 命令环境、Worker 和部署脚本 | 删除 `NIXCACHE_REGISTRY` 和 `NIXCACHE_REGISTRY_KIND`，保留 `NIXCACHE_REPO`。仍可用 `REGISTRY_USERNAME` 或 `OCI_USERNAME` 设置用户名 |
| `gc` 和 `purge` | 删除 `--delete-blobs`、`--strict`、`--no-strict` 及对应 Action 输入和环境变量 `NIXCACHE_DELETE_BLOBS`、`NIXCACHE_STRICT`。构建严格模式和闭包校验保持原样 |

旧配置即使与 GHCR 默认值相同也会在读写前报错。仓库名只接受两段，不能传入主机名或缓存包全路径。例如 `team/nix-cache` 对应的包为 `ghcr.io/team/nix-cache/nix-cache`。两种 GC 策略都支持独立的 `--check-permissions`，该操作会写入空探测产物，与 `--dry-run` 互斥。

`public-nix-ci` 升级 Worker 核心时，还要从 `nix-cache/prepare-workers.mjs` 生成的配置中删除 `NIXCACHE_REGISTRY`。原有 Nix 上游缓存和网关配置可继续使用。

## 直接安装发行工具

从 `v2.0.0` 起，`install` Action 仅使用 Node.js 20+ 直接下载当前平台的 builder 和 proxy，按清单逐一校验 SHA-256，然后将完整工具目录加入 `GITHUB_PATH`。安装过程无需 Nix，不求值 nixpkgs、不构建安装包装，也不拉取 stdenv、编译器或 Apple SDK。GitHub 托管 Runner 自带 Node.js；自托管环境需先准备 Node.js。

默认清单来自当前 Action 目录，显式 `version` 则读取 `repository` 中对应版本的清单。下载或校验失败会清理本次工具目录并停止，不启用半套工具。`source` 输入和源码安装入口已经移除，升级时删除 `with.source`；`SOURCE` 和 `INPUT_SOURCE` 环境变量不再影响安装。`force`、`installed` 和 `bin-path` 保持原有接口。

`test-installer.yml` 在 Linux x86_64、Linux ARM64 和 macOS ARM64 上禁止调用 Nix，安装真实发行产物并执行两个工具，同时验证版本优先级、内容校验失败及清理行为。

[三平台安装验收](https://github.com/ZihanType/nixcache-oci/actions/runs/47752294617)通过：各平台均通过 14 项安装回归，并在禁止调用 Nix 的条件下直接下载和执行两个真实工具，包含旧源码模式环境变量不能触发构建的验证。

## 验证与发布顺序

1. 在维护分支完成格式化、Clippy、依赖更新和功能修复；功能修复与回归测试一同提交。
2. Rust 检查可以本机执行；CI 验证 native、Wasm、Loom、Nix、VM、安装器和 OCI 集成。
3. 推送 main 后，发行工作流再次通过质量门禁，并构建 Linux x86_64、Linux ARM64、Darwin ARM64 工具。macOS 固定使用 `macos-26`，等待可用 Runner。
4. 发布不可覆盖的 `bin-<源码提交>` 产物，并由机器人提交校验清单。发行流程复用质量门禁生成的 Linux x86_64 工具和 Worker 核心，不向生产 GHCR 缓存写入数据。
5. 确认清单所属源码及发行运行成功后，在清单提交上创建稳定发行标签和 GitHub Release。这样标签内的工具、核心和校验信息是完整可消费的版本。

首次 fork 发布前，继承的清单仍可能指向原上游产物；必须完成本 fork 的首次发行，再将消费者切换到稳定标签。临时验证分支和快照在正式验证完成后删除，不进入 main 历史。

## 消费 Worker 核心

```yaml
- uses: ZihanType/nixcache-oci/worker@v3.3.1
  id: core
  with:
    path: worker-package
```

该 Action 下载并校验核心压缩包，输出 `digest` 和 `revision`。消费者将认证、路由等入口与核心组装成部署包，以核心内容散列和自己的入口摘要作为缓存键；无需在消费者编译 Rust。

KV 读取和写入默认关闭，可分别用 `NIXCACHE_KV_READ=true`、`NIXCACHE_KV_WRITE=true` 显式启用。关闭时无需 KV 绑定；开启时使用 SDK 的 JSON 序列化，并校验分片条目数量和 Merkle 散列。

## 依赖更新

工作区依赖由根 `Cargo.toml` 统一关闭默认功能并声明版本，各成员显式启用所需功能。运行 `python3 test/test-workspace-deps.py` 检查清单。更新工具链时同步调整 `default.nix` 和所有工作流的 Rust 版本，运行 `bash test/test-nix-lock.sh` 核对两边的补丁版本。Linux 的两个构建工作流也应使用同一版 `cargo-zigbuild`。

Dependabot 检查 Cargo 和 GitHub Actions 更新。维护者按[更新 Nix 依赖](../README.md#更新-nix-依赖)手动更新并审阅根项目和独立示例的 `flake.lock`。Wasm 测试运行器版本从 Cargo.lock 读取，避免绑定生成器和测试 CLI 版本不一致。Worker SDK 升级时同时核对 worker-build、Wrangler 及真实本地运行时验证。

## Release 构建

根清单启用完整 LTO、单个编译单元和 `panic = "abort"`，以更长的链接时间换取较小的产物。原生工具发生 panic 时进程直接退出。Cargo 通过 `strip = "symbols"` 剥离原生工具的符号。nixpkgs 会关闭 Cargo 的符号剥离，因此 `default.nix` 在打包阶段通过 `stripAllList` 对两个工具执行同样的操作。

Worker 在交给 `wasm-bindgen` 前需要保留 `target_features` 段，因此只对 `nixcache-worker` 设置 `strip = "none"`。比较 Worker 体积时使用 `worker-build --release` 生成的 Wasm 文件和最终压缩包。

## NAR 清单的大小校验

受控 NAR 清单中的归档描述符按 `OciReadLimits.max_streamed_blob_bytes` 校验，默认上限为 16 GiB；读取清单不会读取或分配归档内容。配置、索引、分片及上传时间账本仍使用 64 MiB 的缓冲上限。这样超过 64 MiB 的 NAR 可以正常复用、发现和回收，同时仍拒绝超过流式预算的描述符。

## 上传计量

原生写入客户端设置 `NIXCACHE_UPLOAD_JOURNAL=/绝对路径/uploads.jsonl` 后，以 JSONL 记录每个上传请求的开始和结束；父目录须预先创建。只记录匿名请求编号和 HTTP 客户端实际消费的请求体大小，不保存凭据、地址或内容。HEAD 命中已有 blob 时为零；重试、重复清单 PUT 和发布账本均分别计量，不等于存储净增量。未启用时保持原有行为；只读代理不打开计量文件。

计量文件先追加 `journal/version=1`，再为非空请求追加 `begin/id` 和 `end/id/body_bytes`。正常失败或取消按已消费部分结算；进程被强制终止或写文件失败可能缺少结束记录，消费方必须显示统计不完整，不得把缺失量当作零。文件只做逐请求追加，不为每个流分片写入磁盘。原有回执 `stats.total_bytes_uploaded` 是逻辑内容大小，不能用作实际上传量；捕获 Summary 因此不再展示该旧计数。

## 发布进度

`promote --track-uploads` 默认将进度输出到 stdout，不依赖 `RUST_LOG`。日志按平台显示索引分片读取、回执读取、NAR 受控清单准备、分片写入、账本写入、原子提交及平台入口同步；批处理显示完成数、总数、百分比和耗时，每 100 项或每 15 秒更新一次。计数只在对应操作成功后增加，失败时报告已完成数量；日志写入失败不改变发布结果。所有阶段在原异步任务中执行，不启动后台心跳任务。

输出只含阶段、平台和数量，不输出凭据或内容；NAR 清单准备是复用或建立受控版本，不代表重新上传归档字节。GC 默认保持 stdout 为 JSON 机器结果；显式选择人类日志时显示回收阶段进度。已启动的旧版 CI 不会因代码更新中途改变日志行为。


## 回收日志与审计

`gc --policy last-uploaded` 默认仍逐行输出 JSON；`--report-format human` 显示完整 store 路径、关联归档大小、共享引用、索引移除及每个版本删除请求的结果，同时写入 Actions Summary。`--report-file <路径>`（或 `NIXCACHE_GC_REPORT_FILE`）将同一份结构化事件写成 JSONL；`gc` Action 自动启用人类输出，并通过 `report-file` 输出提供文件路径，调用方可使用 `actions/upload-artifact` 保存附件。

大小按 GHCR 实际保存的 NAR 归档表示核算，以内容摘要去重，KB/MB/GB 按 1024 进位。已不存在的版本只确认账本，不重复计入本次删除量；接口已接受删除、最终确认版本消失和后台物理空间回收分别说明。Summary 最多列出 200 条明细，完整列表见步骤日志及报告附件。失败时保留已确认请求，不把尚未完成的计划写成已删除。

待删路径随账本持久化，分批删除或重试时仍可追溯；重新发布活跃内容、或确认归档已删除后移除关联记录。旧账本兼容读取；旧待删记录和未发布孤立归档没有路径依据时，明确显示未知，不猜测路径。所有平台活跃引用保护和删除数量上限保持生效。

最近上传策略严格按调用方传入的天数判断过期；额外 OCI 标签不构成续期或永久保留理由。确认所有平台无活跃引用并验证受控 NAR 清单后，GHCR 按版本删除，关联标签一同消失。批次上限只限制单轮处理量，剩余内容由后续 GC 继续处理。


## 不可变元数据复用

原生命令设置 `NIXCACHE_METADATA_CACHE_DIR=/绝对路径/metadata-cache` 后，将经过摘要校验的 OCI 清单、v8 根索引、分片及时间账本按原始保存形式写入目录。成功写入 GHCR 的元数据也会预热副本，供后续独立进程复用。当前 `promote` 与 GC 在同一 Runner 时直接共享目录；跨 job 可用 `actions/upload-artifact` / `actions/download-artifact` 传递该目录，不包含 NAR 数据流、令牌、认证头或请求地址。

缓存键包含完整资源地址的散列及内容摘要，以区分 registry、仓库和对象。每次仍实时读取可变 tag，依据其当前指向的摘要选择副本；包版本列表、NAR 存在性检查及删除请求也保持实时。缓存命中仍校验摘要、描述符大小和原有结构/Merkle 约束；缺失、损坏或不可读时回源，写副本失败只计入统计，不改变权威操作结果。

目录使用 `v1` 布局，每对象最多 64 MiB，文件先写临时位置再原子替换；目录可随时删除并重新生成。默认关闭，仅原生后端支持本地文件，Worker 不启用文件缓存或 KV。一次传输计数对应一次客户端传输调用，HTTP 库处理的重定向跳数不单独展开。

### 发布与回收耗时定位

`promote --track-uploads` 默认显示各阶段及总耗时，GC 使用 `--report-format human` 显示相同的阶段统计。阶段结束或失败时输出毫秒精度的经过时间；启用 `NIXCACHE_METADATA_CACHE_DIR` 后，同时输出该阶段的缓存命中、未命中（含无效副本）、本地写入/写入失败、GET/HEAD/写入/DELETE 调用次数、瞬态错误重试次数及计划退避时间。计数是 transport 接口调用，包含认证和重试，不细分 HTTP 重定向跳数。

GC 单独显示过期路径与存活引用计算、孤立 NAR 扫描、删除权限探测、版本删除和结果确认。索引加载和发布继续细分到各平台分片、根索引、账本、顶层提交和平台入口同步。没有候选 NAR 时明确跳过删除权限探测。删除阶段的其他显式等待包含 GitHub 连续版本删除间的固定一秒间隔；等待数值是请求的累计延迟，不等同于阶段经过时间，不能相减得出准确的网络耗时。

这些统计直接写入进度日志，不依赖 `RUST_LOG`，不增加 GHCR 请求，也不混入默认 JSON 输出或扩大存储占用 Summary。先比较冷/热索引加载以及各写入阶段，再决定下一轮优化，避免仅凭总耗时猜测瓶颈。
