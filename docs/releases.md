# 工具发行与消费

发行产物包括三个平台的 `nixcache`。稳定标签指向包含已验证产物清单的提交，`release-manifest.json` 的 `version` 记录编译这些产物的源码提交。

## 变更记录

### 未发行

- 增加 [独立加密备份及受控恢复](recovery.md)，两种恢复方式都作废所有旧设备令牌，重签并完成验收后才能开放。
- 分开统计构建前覆盖、同轮跨机复制和重跑复用，记录构建期间的实际上传量、传输重叠和收尾耗时。存储盘点由 D1 与 GHCR 共同核对，`nixcache usage` 独立报告 Cloudflare 账户与项目的免费额度用量。
- `nixcache init` 仅向 GHCR 写入固定空标记。初始化和发布都要核实包归属、私有可见性和匿名拉取遭拒。关闭 `NIXCACHE_REQUIRE_PRIVATE` 不能跳过写入保护。
- 原名重建的 `delete-package --dry-run` 在本机列出版本和标签。执行时必须提供同一份预览的确认值，目标或范围变化时停止，空包跳过删除。

### v11.1.0

- 临时代理自动复用与发行清单匹配的本地程序。修复 Flake 插值后找不到相邻脚本、临时端口冲突和重试重复登录的问题。
- 个人代理按命令隔离构建前检查。索引或归档校验失败时禁止降级，完整响应提前结束也会报错。`--private-only` 故障时只允许重试或退出。
- 注销时同时报告凭据、会话和残片清理结果。CI 的传输策略、存储格式和签名不变。

### v11.0.0

- Home Manager 的临时代理命令改为 `nixcache exec-temporary`，对应的脚本为 `nix/exec-temporary.sh`，Flake 导出 `lib.execTemporary`。配置中的临时端口改为 `temporaryPort`。
- 凭据选择前显示存储方式、已有会话受到的影响和常驻服务的凭据要求。目录模式仍须显式指定闲置保留小时数。
- 原生代理、缓存格式和 CI 传输方式不变。

### v10.0.0

- 个人代理必须明确选择内存或目录模式。目录模式的绝对路径、共享配额和闲置保留小时数不再提供默认值。Home Manager 还需指定 `requireTmpfs`。
- 首次部署支持 `--partial-ttl-hours`。交互时逐项询问，非交互时缺少必要参数会在启动代理前退出。
- CI 保持普通传输。缓存格式与签名不变，无需清空缓存。

### v9.0.0

- Home Manager 提供 `nixcache exec -- 命令` 和 `nixcache bootstrap 参数 -- 命令`。单文件工具仍可用于代理和 CI。源码引导脚本通过 `--config` 接收缓存配置。
- 移除项目发现、实例选择以及系统切换接口。调用方自行确定目标与命令，需要提权或验证常驻服务时显式选择。故障时可通过 `--require` 为仅复制模式指定需要预取的完整闭包。
- 缓存格式、签名、CI Action 和原生程序调用方式不变，无需清空缓存。

### v8.0.1

- 官方归档从已验签元数据读取压缩文件的摘要与大小。直接发起分段请求，遇到源忽略 Range 时复用并校验完整响应。内存盘卸载后回退到进程内存，无法满足的预留不再驱逐可续传的闲置分段。
- 个人代理启动时通过 `--trusted-key` 指定私有签名公钥。Home Manager 和引导命令自动传入。分片或归档读取失败时阻止新构建并询问，内容或签名校验失败时停止。修复全局选项被识别成命令以及临时凭据无法重试的问题。
- 非提权构建会核对目标 daemon 的信任状态。引导和常驻服务统一使用工具自带的发行清单。CI 保持普通传输，存储格式不变。

### v8.0.0

- 提供不固定调用方 nixpkgs 的发行包和 Home Manager 模块。在用户服务启动前可独立引导，日常命令在缓存故障时由用户选择是否继续。

- 个人机器通过本地代理直接读取缓存。加入系统凭据管理、本地认证、分段并发、磁盘续传和手动清理。CI 默认按普通方式传输。
- 移除 Worker 发行产物、配套 Action 和网关统计。缓存存储格式与签名不变，升级无需重建缓存包。使用方需单独安排客户端迁移及旧服务退役。

### v7.3.1

- GHCR 归档和清单的 HEAD 请求在临时断连、超时或网关错误时最多重试两次。保留归档大小、权限和请求预算检查。
- 发布计划准备失败时保存加密未提交凭据。只重跑发布可沿用原回执重新准备，前提是能逐次证明未进入提交。已有计划或发布记录仍只读恢复，旧运行无法追补凭据。无需迁移缓存或重建索引。

### v7.3.0

- 支持从失败构建的目标图捕获已实现的依赖。即使全部系统根失败，仍可发布成功产物，按原始快照检查签名、私有归档和独立探针。没有成功产物时跳过空发布。
- 发布和验收 Action 增加必填的 `receipt-attempts`，按回执来源区分补发新构建与只读重试。升级时同步切换捕获、发布和验收步骤，保留现有缓存、账本及读取网关。

### v7.2.0

- 支持轻量和完整两级验收。发布计划与记录冻结原始快照和验收级别，重跑不进行二次发布。切换时等待旧工作流结束，并统一更新发布和验收 Action，保留现有缓存。
- 轻量验收流式核对新上传的运行时归档，避免递归复制旧依赖。完整验收按需清理磁盘。摘要展示验收级别、原因、分阶段耗时和实际下载量。

### v7.1.0

- `report worker` 和 `report overview` 通过 Cloudflare CLI 复用已有登录。查询网关统计的机器需安装支持 `cf analytics-engine sql query` 的版本。无需重新部署 Worker，已有统计和采样口径保持不变。
- 查询无记录时返回空数组，失败时返回 `worker: null` 并给出脱敏提示。单独查询网关失败时以非零状态退出，保留上次成功的 HTML。总览仍展示其余可用数据。

### v7.0.0

- 新平台回执按路径保存单一处理结果，拒绝不完整捕获。生产索引、上传时间账本和归档保持原格式，无需清包。
- 提交前冻结生产清单，支持只读核对和恢复发布记录。独立验收按原始摘要下载，窗口从 GHCR 提交成功起算 24 小时。
- 新增本地历史报告、独立加密观测、复用率与保留策略模拟，以及读取网关的来源标记。
- 原生代理与 Worker 共用归档定位和分片校验规则。
- GC 的孤立归档和历史快照共用候选版本列表，实际删除仍重新复核。

### v6.0.2

- 上传计量区分未获分配 Runner 和实际执行后缺失的日志。计量异常不再导致有效上传失败，原始日志保留 7 天，汇总与加密存储报告保留 30 天。
- 以结构化进度记录发布阶段耗时。生产存储格式不变，升级保留现有缓存。

### v6.0.1

- 修复全部 32 个分片非空时无法发布和读取的问题。v10 生产清单需容纳根索引、账本以及 32 个分片，共 34 层。新增完整清单的提交和读取测试，并验证第 35 层仍被拒绝。发布端和读取端都应使用修复版。
- v6.0.0 的首次发布若在提交清单前失败，保留已经初始化的包并使用修复版重新构建。未提交的分片不会成为生产入口。

### v6.0.0

- 索引升级为 v10，按 32 片存储。一次提交根索引、独立账本层和内容分片。按[切换流程](operations.md#从旧版切换)清空旧包、原名重建，所有调用方和 Worker 一起升级。
- 新增 `nixcache artifact`，支持加密回执、报告和诊断，使用本地凭据库和密码加密备份。Action 通过 `artifact-key` 和 `input-id-file` 接收密钥与输入文件，上传计量按任务匹配。
- 代理启动时刷新索引，同机捕获复用元数据。Worker 按目标和凭据复用客户端，仅在明确缺失时向官方缓存回源。
- 无变化的 GC 跳过提交。超过 72 小时的受控无标签历史版本和 NAR 共用删除上限。盘点按请求完成顺序补入工作。

- 三个平台的原生工具固定 mimalloc 的编译时间。Apple Silicon 工具在生成 Mach-O UUID 前排除临时路径和目标文件修改时间。
- 原生、Loom 和 Wasm 测试使用 nextest。文档测试仍由 Cargo 单独执行。CI 原生单测只保留行号调试信息。
- Linux 构建和安装验证统一使用 Ubuntu 26.04。在同一台 ARM64 runner 上先构建并运行 Linux 工具，再交叉编译和检查 Apple Silicon 工具。两份产物各自上传。
- CI 共享 Cargo 下载缓存，按任务更新编译缓存，普通 PR 只读。x86_64 正式工具和 GHCR 测试工具共用编译环境。

### v5.0.1

- `nixcache init` 和 `actions/init` 分别提示目标包为公开、企业内部可见或无法确认可见性。错误包含目标包名、排查方法和重试指引。私有性要求、初始化写入条件和缓存格式不变。

### v5.0.0

- 新增 `nixcache init` 和 `actions/init`。新缓存包首次使用前单独初始化一次，重复执行保留现有索引和账本。v4 缓存无需迁移或清空。
- 移除 `capture --prepare-private` 和普通捕获时的隐式建包。调用方移除逐次准备任务，新包按[初始化手册](operations.md#初始化缓存包)操作。初始化计量在独立工作流里沿用 `report` 的 `prepare-step`。
- Worker 本地开发和 CI 运行时验证改用 Cloudflare CLI 的 `cf dev` 和 Cloudflare Vite 插件。发行包仍包含 `worker-build` 生成的 `build/` 目录。
- 工具和 Worker 共用仓库根目录的 [`release-manifest.json`](../release-manifest.json)。安装验收和清单提交都会核对候选清单的源码提交。
- 移除 Nix 打包、示例和手动查询本仓库构建结果的 `outputs` 选项。其他项目仍可使用 `nixcache list --flake-path` 配合 `--attributes` 查询构建结果。
- `actions/install` 只使用 Action 自带的发行清单，删除 `repository`、`version`、`force` 输入和环境变量覆盖。复用已有工具前先校验 SHA-256。

### v4.0.0

- 各平台共用一个生产索引。新格式不读取旧版缓存，也不会自动删除旧数据，详见[操作手册](operations.md#从旧版切换)。
- 将 `nixcache-builder` 和 `nixcache-proxy` 合并为 `nixcache`。Nix 软件包统一为 `nixcache` 和 `nixcache-bin`。
- 将 Action 集中到 `actions/<名称>/`，移除根 Action 和 `build`、`setup`、`list`、`purge` 四个入口。命令行保留 `nixcache list` 条件查询。

## 产物与安装

| 系统 | 发行文件 |
| --- | --- |
| x86_64-linux | `nixcache-x86_64-linux` |
| aarch64-linux | `nixcache-aarch64-linux` |
| aarch64-darwin | `nixcache-aarch64-darwin` |

在工作流中用完整发行标签选择 Action 及其配套工具。`actions/install` 通过 Node.js 20+ 读取同版清单，按当前平台校验 PATH 中的 `nixcache`。SHA-256 匹配时复用并输出 `installed=false`。工具缺失、不可读或校验不符时下载到独立目录，校验通过后才设置执行权限、加入 PATH 并输出 `installed=true`。两种情况都通过 `bin-path` 返回工具目录。安装过程不调用 Nix。

## 验证与发布顺序

1. 在维护分支完成格式化、Clippy、依赖更新和功能修复；功能修复与回归测试一同提交。
2. Rust 检查可以在本机执行。CI 验证原生工具、Loom、安装器和 OCI 集成，并用真实 Nix 检查缓存的读写与签名。
3. 推送 main 后，[发行工作流](../.github/workflows/release-and-cache.yml) 再次通过质量门禁，在 Linux 上生成全部产物。Linux x86_64 工具复用质量门禁的产物。Apple Silicon 工具必须通过静态检查，构建失败或产物缺失时停止发布。
4. 发布不可覆盖的 `bin-<源码提交>` 预发行产物。Linux x86_64 和 ARM64 分别读取候选清单，在禁用 Nix 的环境中下载、校验并运行工具。两者都成功后，机器人才提交同一份清单。发行验证只使用独立的 GHCR 测试包。
5. 确认清单所属源码及发行运行成功后，在清单提交上创建稳定标签和 GitHub Release。发行说明中单独注明 macOS 真机验证状态。

首次提供单文件工具时，先生成包含三个平台工具的清单，再让消费者切换到对应稳定标签。生产发行只使用正式二进制。带 `test-ghcr` 的测试工具和账本测试程序放在独立测试产物中。

## 在 Linux 构建 Apple Silicon 工具

发行工作流使用 Rust 的 `aarch64-apple-darwin` 目标、Zig 0.17.1 和 `cargo-zigbuild` 0.25.0，最低系统版本为 macOS 11。无需完整 Apple SDK。[框架声明](../scripts/darwin)只列出工具引用的系统符号及加载路径，macOS 运行时通过系统的 Security 和 CoreFoundation 框架校验证书、访问钥匙串。附件密钥和读取凭据的管理需要 [Security.tbd](../scripts/darwin/Security.framework/Security.tbd) 声明 `SecItemAdd`、`SecItemCopyMatching`、`SecItemUpdate` 和 `SecItemDelete`。Linux 仅负责链接，交叉编译时不会接触用户的钥匙串。依赖升级后若链接失败，核对实际新增的接口及最低系统版本，再更新声明。保持未解析符号导致链接失败的默认行为。

已安装上述工具时，可在仓库根目录用 fish 复现构建和检查。

```fish
bash scripts/build-release-tool.sh aarch64-apple-darwin
set target_dir (cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
node scripts/verify-darwin.mjs "$target_dir/aarch64-apple-darwin/release/nixcache"
```

构建后和生成发行清单前都会检查 Mach-O 可执行格式、ARM64 架构、系统库依赖和临时签名的代码页摘要。临时签名用于本机执行，不提供开发者身份认证或 Apple 公证。

## 手动验证 macOS 发行标签

在 Actions 中选择[验证发行二进制直接安装](../.github/workflows/test-installer.yml)，从 main 手动运行并填入完整发行标签。也可在命令行运行。

```fish
gh workflow run test-installer.yml --ref main -f release-tag=v6.0.1
```

`macos-26` Runner 检出该标签，按清单下载工具并核对 SHA-256，执行 `codesign --verify --strict`、`nixcache --version` 和 `nixcache --help`。随后通过 `nixcache list` 匿名读取按运行编号生成的 GHCR 路径。仅接受索引缺失或 `https://ghcr.io/token` 对未知包的匿名令牌请求明确返回 403。其他 HTTP 错误、证书错误和连接失败都会阻止通过。整个任务无需编译工具、访问生产缓存或授予写入权限。此检查独立于自动发行，原因见[架构决策](adr/0013-cross-compile-darwin-on-linux.md)。

## 依赖更新

工作区依赖由根 `Cargo.toml` 统一关闭默认功能并声明版本，各成员显式启用所需功能。运行 `python3 test/test-workspace-deps.py` 检查清单。原生工具的构建与测试统一使用 Rust `stable`。三个发行目标通过[同一安装脚本](../scripts/install-zigbuild.sh)固定 Zig 和 `cargo-zigbuild` 的版本。后者优先使用 Python 包 `ziglang` 提供的编译器，升级时在脚本中一起核对两者。

Dependabot 检查 Cargo 和 GitHub Actions 更新。

## Release 构建

三个原生工具共用[发行构建脚本](../scripts/build-release-tool.sh)。在仓库根目录运行 `bash scripts/build-release-tool.sh <目标>`，目标可选 `x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl` 或 `aarch64-apple-darwin`。

脚本设置 `SOURCE_DATE_EPOCH=1`，让 mimalloc 诊断信息中的编译时间固定为 UTC 1970 年 1 月 1 日 00:00:01。这样只改文档或工作流时，提交时间不会改变工具内容。Zig 本地缓存按该值隔离。x86_64 任务先校验并上传正式工具，再以 `test-ghcr` 模式构建测试工具，避免切换编译环境导致原生依赖重复编译。

Darwin 链接时额外给 Zig 传入 `-s`。Zig 计算 Mach-O UUID 时会读取符号表，其中的 `N_OSO` 记录可能含有 Rust 临时目录名和目标文件修改时间。等到 Cargo 在链接后剥离符号时，UUID 已经确定。复核可复现性时，使用相同源码、工具链和目标，在两个独立的干净环境中构建，逐字节比较完整的可执行文件，保留 UUID 和签名。

[Cargo 缓存](../.github/actions/cargo-cache/action.yml)由静态检查统一保存下载的包、索引和 Git 数据库。根据[三种缓存方案的实测结果](ci-cache.md)，ARM64 发行构建和 Loom 只读下载缓存。原生单测和 x86_64 工具在保存前清除工作区成员的编译产物，Clippy 保留完整的 `target/`。

编译缓存按 runner 架构、任务和 Rust 安装步骤的 `cachekey` 分开。x86_64 工具的恢复前缀还包含 Zig 安装脚本和构建脚本的摘要。依赖版本变化时由 Cargo 判断哪些包需要重新编译。

main 和临时验证分支在任务成功后用运行编号和尝试编号保存新缓存。普通 PR 只读。CI 汇总任务确认新缓存已存在，再按 ID 清理同一分支、架构和任务下更早的缓存。临时分支读取 main 的缓存时不会删除 main 的记录。删除临时分支时按 [AGENTS.md](../AGENTS.md#验证方式) 清理剩余缓存。

根清单启用完整 LTO、单个编译单元和 `panic = "abort"`，以更长的链接时间换取较小的产物。原生工具发生 panic 时进程直接退出。Cargo 通过 `strip = "symbols"` 剥离原生工具的符号。

## NAR 清单的大小校验

受控 NAR 清单中的归档描述符按 `OciReadLimits.max_streamed_blob_bytes` 校验，默认上限为 16 GiB；读取清单不会读取或分配归档内容。配置、索引、分片及上传时间账本仍使用 64 MiB 的缓冲上限。这样超过 64 MiB 的 NAR 可以正常复用、发现和回收，同时仍拒绝超过流式预算的描述符。

## 上传计量

原生写入客户端设置 `NIXCACHE_UPLOAD_JOURNAL=/绝对路径/uploads.jsonl` 后，以 JSONL 记录每个上传请求的开始和结束；父目录须预先创建。只记录匿名请求编号和 HTTP 客户端实际消费的请求体大小，不保存凭据、地址或内容。HEAD 命中已有 blob 时为零；重试、重复清单 PUT 和发布账本均分别计量，不等于存储净增量。未启用时保持原有行为；只读代理不打开计量文件。

计量文件先追加 `journal/version=1`，再为非空请求追加 `begin/id` 和 `end/id/body_bytes`。正常失败或取消按已消费部分结算；进程被强制终止或写文件失败可能缺少结束记录，消费方必须显示统计不完整，不得把缺失量当作零。文件只做逐请求追加，不为每个流分片写入磁盘。原有回执 `stats.total_bytes_uploaded` 是逻辑内容大小，不能用作实际上传量；捕获 Summary 因此不再展示该旧计数。

## 发布进度

`nixcache promote` 默认将进度输出到 stdout，不依赖 `RUST_LOG`。日志显示索引分片读取、回执读取、NAR 受控清单准备、分片写入、账本写入和全局索引原子提交。批处理显示完成数、总数、百分比和耗时，每 100 项或每 15 秒更新一次。计数只在对应操作成功后增加，失败时报告已完成数量；日志写入失败不改变发布结果。所有阶段在原异步任务中执行，不启动后台心跳任务。

输出只含阶段、平台和数量，不输出凭据或内容；NAR 清单准备是复用或建立受控版本，不代表重新上传归档字节。GC 默认保持 stdout 为 JSON 机器结果；显式选择人类日志时显示回收阶段进度。已启动的旧版 CI 不会因代码更新中途改变日志行为。


## 回收日志与审计

`nixcache gc` 默认仍逐行输出 JSON；`--report-format human` 显示完整 store 路径、关联归档大小、共享引用、索引移除及每个版本删除请求的结果，同时写入 Actions Summary。`--report-file <路径>`（或 `NIXCACHE_GC_REPORT_FILE`）将同一份结构化事件写成 JSONL；`gc` Action 仅公开汇总数量和大小，通过 `report-file` 输出提供加密文件路径，调用方可使用 `actions/upload-artifact` 保存附件。

大小按 GHCR 实际保存的 NAR 归档表示核算，以内容摘要去重，KB/MB/GB 按 1024 进位。已不存在的版本只确认账本，不重复计入本次删除量；接口已接受删除、最终确认版本消失和后台物理空间回收分别说明。Summary 最多列出 200 条明细，完整列表见步骤日志及报告附件。失败时保留已确认请求，不把尚未完成的计划写成已删除。

待删路径随账本持久化，分批删除或重试时仍可追溯；重新发布活跃内容、或确认归档已删除后移除关联记录。未发布孤立归档没有路径依据时，明确显示未知，不猜测路径。所有平台活跃引用保护和删除数量上限保持生效。

最近上传策略严格按调用方传入的天数判断过期；额外 OCI 标签不构成续期或永久保留理由。确认所有平台无活跃引用并验证受控 NAR 清单后，GHCR 按版本删除，关联标签一同消失。批次上限只限制单轮处理量，剩余内容由后续 GC 继续处理。


## 不可变元数据复用

原生命令设置 `NIXCACHE_METADATA_CACHE_DIR=/绝对路径/metadata-cache` 后，将经过摘要校验的 OCI 清单、v9 根索引、分片及时间账本按原始保存形式写入目录。成功写入 GHCR 的元数据也会预热副本，供后续独立进程复用。当前 `promote` 与 GC 在同一 Runner 时直接共享目录；跨 job 可用 `actions/upload-artifact` / `actions/download-artifact` 传递该目录，不包含 NAR 数据流、令牌、认证头或请求地址。

缓存键包含完整资源地址的散列及内容摘要，以区分 registry、仓库和对象。每次仍实时读取可变 tag，依据其当前指向的摘要选择副本；包版本列表、NAR 存在性检查及删除请求也保持实时。缓存命中仍校验摘要、描述符大小和原有结构/Merkle 约束；缺失、损坏或不可读时回源，写副本失败只计入统计，不改变权威操作结果。

目录使用 `v1` 布局，每对象最多 64 MiB，文件先写临时位置再原子替换；目录可随时删除并重新生成。默认关闭，仅原生后端支持本地文件。一次传输计数对应一次客户端传输调用，HTTP 库处理的重定向跳数不单独展开。

### 发布与回收耗时定位

`nixcache promote` 默认显示各阶段及总耗时，GC 使用 `--report-format human` 显示相同的阶段统计。阶段结束或失败时输出毫秒精度的经过时间；启用 `NIXCACHE_METADATA_CACHE_DIR` 后，同时输出该阶段的缓存命中、未命中（含无效副本）、本地写入/写入失败、GET/HEAD/写入/DELETE 调用次数、瞬态错误重试次数及计划退避时间。计数是 transport 接口调用，包含认证和重试，不细分 HTTP 重定向跳数。

GC 单独显示过期路径与存活引用计算、孤立 NAR 扫描、删除权限探测、版本删除和结果确认。索引加载和发布继续细分到全局索引的分片、根索引、账本和顶层提交。没有候选 NAR 时明确跳过删除权限探测。删除阶段的其他显式等待包含 GitHub 连续版本删除间的固定一秒间隔；等待数值是请求的累计延迟，不等同于阶段经过时间，不能相减得出准确的网络耗时。

这些统计直接写入进度日志，不依赖 `RUST_LOG`，不增加 GHCR 请求，也不混入默认 JSON 输出或扩大存储占用 Summary。先比较冷/热索引加载以及各写入阶段，再决定下一轮优化，避免仅凭总耗时猜测瓶颈。
