# 缓存操作手册

本文适用于 v11.1.0。所有写入、发布与 GC 都以同一 GHCR 包为单位。使用方需要保证同一个包只有一个发布者，并让维护和发布互斥。

## 配置目标和签名

- `--repo owner/repo` 或 `NIXCACHE_REPO` 接受 GitHub 仓库名。工具统一追加 `/nix-cache`，例如 `owner/nix-cache` 对应 `ghcr.io/owner/nix-cache/nix-cache`。三段式路径会报错。
- GitHub 令牌可通过 `GITHUB_TOKEN`、`GH_TOKEN` 或已登录的 `gh` 提供。用户名可通过 `REGISTRY_USERNAME` 指定。读取私有包需要读取权限，上传需要写入权限，删除还需要允许管理包的凭据。
- 捕获时提供 `--signing-key-file` 或 `NIXCACHE_SIGNING_KEY_FILE`。将可信 Nix 公钥独立存放在 `NIXCACHE_PUBLIC_KEY` 中，发布和验收均使用这份配置。读取端也需要配置可信公钥。不要从待验收回执中取出公钥并直接信任。
- 初始化、捕获、发布和回收始终核实私有性，省略 `NIXCACHE_REQUIRE_PRIVATE` 或设为 `false` 也不能绕过写入保护。

## 初始化缓存包

每个新目标只需成功执行一次 `nixcache init --repo owner/repo`，或在独立手动工作流中使用以下步骤。所有平台共用同一个缓存包。整包删除后才需要重新初始化，日常 GC 清空条目后仍可正常发布。初始化无需签名密钥或 Nix。

```yaml
permissions:
  contents: read
  packages: write
steps:
  - name: 初始化缓存
    uses: ZihanType/nixcache-oci/actions/init@v11.1.0
    env:
      NIXCACHE_REQUIRE_PRIVATE: 'true'
    with:
      repo: owner/repo
      metrics: 'true'
```

普通构建不负责建包。遇到缺包或缺初始化标记，先确认目标和权限。只有确认是新缓存或初始化未完成，才运行 [init](../actions/init/action.yml)。详见 [ADR-0028](adr/0028-store-cache-metadata-in-d1.md)。

首次建包只写入 `nixcache-initialized` 标记。它的配置和唯一的内容层都引用 `{}`，不含仓库来源、构建信息、索引或账本。已有标记只做校验。若已有版本且没有新标记，请先核对是否尚未完成原名重建。禁止覆盖或清空旧数据。

工具从 GitHub Packages 核对归属、包名、类型和 Private 可见性，再用当前凭据读取标记、用独立匿名客户端尝试同一次拉取。首次收到 Bearer 认证质询时仍须尝试匿名获取令牌。匿名可读、认证服务故障、未知可见性、标记损坏或缺失都会阻止上传。初始化成功后，发布方仍会重新检查。

初始化未通过可见性检查时，按错误中的目标包名和实际状态排查。确认目标可用后，重新运行 `nixcache init` 或对应的初始化工作流。

- `public` 表示公开。用 `playwright-cli` 在 Package settings 核对目标。按 [GitHub 可见性说明](https://docs.github.com/en/packages/learn-github-packages/configuring-a-packages-access-control-and-visibility)检查页面是否允许设为 Private。允许时设为 Private，重新运行初始化验证。无法设为私有或无法核实结果时停止。
- `internal` 表示企业内部可见。请管理员在 Package settings 将目标设为 Private 并确认 Actions 访问权限。
- 无法确认可见性时，检查仓库名、令牌的包读取权限和 Actions 访问权限。GitHub 的 404 可能来自目标不存在或访问受限。若刚创建包，等服务同步后再重试。

## 捕获构建结果

[快速开始](../README.md#从一次构建开始)提供单次构建示例。每次捕获只接受一种输入。

| CLI | Action 输入 | 捕获范围 |
| --- | --- | --- |
| `--build-json build.json` | `build-json` | 默认 `runtime-closure`，去重所有返回的输出并纳入运行时闭包 |
| 增加 `--capture-mode build-closure` | `capture-mode: build-closure` | 额外纳入已实现的构建依赖，要求每条结果都有可用的 `drvPath` |
| 增加 `--capture-mode roots-only` | `capture-mode: roots-only` | 只捕获根，不适用于完整闭包验收 |
| 重复传 `--path /nix/store/...` | `paths` 每行一个路径 | 仅支持运行时闭包 |

如果 `nix build --keep-going --json` 失败，标准输出可能为空。调用方可以从同一份构建输入取得本轮所有目标的 `drvPath`，把 `{"failedBuild":["/nix/store/…-target.drv"]}` 写入 `build-json` 文件，提供独立探针并选择 `build-closure`。工具只查询这些目标已实现的输出和构建依赖。成功目标仍有运行时闭包，其他产物按构建依赖验收。

`actions/capture` 的 `result` 输出为 `complete`、`partial` 或 `empty`。前两种都必须成功保存完整回执。图中没有已实现输出时返回 `empty`，不上传源码、探针或回执。直接运行 CLI 遇到空捕获会报错。上传错误或校验失败时必须保留失败结论，禁止当作空捕获。

构建由调用方控制。工具不扫描输出链接或构建前后的 store 差集，也不额外实现未返回的输出。需要构建依赖时，避免在捕获前清理 derivation 和已实现的工具。每轮使用独立的 `--output-receipt` 文件，默认写入 `receipt.json`。

## 官方缓存查询

`nixcache capture` 默认查询官方缓存，适用于所有捕获模式。生产索引命中的路径仍先核对内容和签名，继续复用和续期。其余路径按以下规则处理。

- 已有官方签名时，使用 [Nix 默认的官方公钥](https://nix.dev/manual/nix/stable/command-ref/conf-file.html#conf-trusted-public-keys) 在本地验签。验签通过即可免上传。只有签名名称相同无法通过验证。
- 仅有第三方签名时，向 `https://cache.nixos.org/<路径哈希>.narinfo` 发起匿名 GET。查询只发送路径哈希，不携带注册表凭据，不跟随重定向，不下载或探测 NAR。无签名、含本仓库签名、已有官方签名、探针及忽略的文件均不触发查询。
- 只有当官方 Ed25519 签名有效，且完整路径、NAR 散列、未压缩大小和引用集合与本地一致时才跳过上传。压缩方式可以不同。同一路径的官方签名有效但内容不同，整次捕获在上传前停止。404、超时、签名无效、元数据格式错误或响应超过 1 MiB 时，保留本地上传流程。
- 每次捕获按路径哈希去重，最多 8 路并发，单次请求最多 5 秒，整批最多 60 秒。Summary 单列发起查询次数、经查询免上传和回退上传的路径数。回退包含超过整批时限而未发出请求的路径。

官方可替代路径仍在捕获集合中，在回执中标记为 `official`，不计入新增上传或私有缓存续期。回执保留官方签名，发布和验收会离线复核。查询只确认官方签名的元数据，读取方仍需能从官方缓存取得对应归档。完整验收会实际下载运行时闭包。详见 [ADR-0006](adr/0006-verify-official-substitutes.md)。

要避免向官方服务发送第三方产物的路径哈希，使用 `--check-official-cache=false` 或 `NIXCACHE_CHECK_OFFICIAL_CACHE=false`。`capture` 的 `with` 支持 `check-official-cache: 'false'`。关闭网络查询不影响本地验签和生产索引复用。

## 加密附件

首次配置时运行 `nixcache artifact init-key --repo owner/ci --backup /path/to/private/artifact-key.age`。按提示输入备份密码。工具生成密钥，保存到当前用户的 macOS 钥匙串或 Linux Secret Service，并设置指定仓库的 `NIXCACHE_ARTIFACT_KEY`。妥善保管密码。只有加密备份可以提交到私有配置仓库，避免把明文密钥交给 Git、Nix 或命令行参数。

其他机器运行 `nixcache artifact import-key /path/to/private/artifact-key.age`，输入密码后即可用 `nixcache artifact decrypt receipt.enc --output receipt.json`。无本地凭据库时，解密命令追加 `--backup /path/to/private/artifact-key.age`，每次交互输入密码。Linux 使用 `secret-tool` 连接凭据库。

在捕获、发布、验证、GC 和存储盘点 Action 传入 `artifact-key: ${{ secrets.NIXCACHE_ARTIFACT_KEY }}`。每个平台只传一份加密回执，保留一天。加密发布计划和发布记录保留两天。GC 明细和失败诊断加密保留七天。上传汇总、加密存储盘点和加密观测记录保留 30 天。传递构建输入时用 `nixcache artifact seal inputs` 与 `nixcache artifact open inputs`，用本地文件传入输入标识，避免在任务输出中暴露内容。附件用途、仓库、运行、尝试和可用的平台、输入与目标必须匹配。计量日志只包含上传计数和字节。

## 发布与验收

1. 为初始化、构建、发布、GC 和一致性盘点配置同一个互斥组。主流程需要 `packages: write`，跨任务读取回执需要 `actions: read`。
2. 每个平台通过 `actions/proxy` 的 `operation: start` 启动本地代理，启动会刷新生产索引并与捕获共用本机的不可变元数据缓存。一次 `nix build --json` 可以接收多个配置。相同依赖在 Runner 的 Nix store 内复用，代理仅读取已发布的条目。在 `if: always()` 步骤中用 `operation: stop` 清理代理。
3. 每个平台调用 `actions/capture`，传入 `system`、`build-json`、`signing-key`、`public-key`、`input-id-file` 和 `probe`。输入标识应覆盖源码和锁文件，探针使用本轮独立上传的小型无引用路径。回执保留一天。
4. 在单独发布任务内调用 `actions/promote`，提供 `public-key`、与任务显示名一致的 `publish-job`、逗号分隔的参与平台 `systems` 和各平台生成回执时的尝试编号 `receipt-attempts`，例如 `{"x86_64-linux":2,"aarch64-darwin":1}`。Action 从本轮 `nixcache-inputs` 下载 `input.enc` 并校验平台回执，保存加密计划后提交生产清单。提交成功后保存独立发布记录。
5. 在只读任务安装 Nix 和匹配版本的工具，给 `actions/verify` 传入相同的 `systems`、`receipt-attempts`、`repo`、`public-key` 和 `artifact-key`。只需 `packages: read` 与 `actions: read`。按原始快照核对私有路径、签名及归档大小，每个平台的独立探针都从空文件缓存验收。仅允许索引中缺失且有可信官方签名的路径从官方缓存下载。

重跑构建产生新回执时，按最新构建尝试编号保存一组新的发布凭据。沿用同一输入中未重跑平台的有效回执。只重试发布或验收时传递原编号。仅有构建依赖的平台也要校验独立探针，摘要会明确说明缺少系统根产物。

读取 GHCR 元数据或用 HEAD 核对归档大小时，连接中断、超时和 HTTP 502、503、504、522、524 会按 250 毫秒和 500 毫秒的间隔最多重试两次。重试只针对失败的读取。权限、归档缺失和大小冲突仍按原规则处理。使用独立请求预算的盘点不会叠加重试。

### 登记 CI 构建通知

在受信任的 Linux 或 macOS 构建作业中，用 `nix build --dry-run --offline --json --no-link` 预演本平台配置。把返回数组放入 JSON 清单的 `targets` 字段，保留每项的 `drvPath`、输出名和路径。其余字段均为字符串。

| 字段 | 依据 |
| --- | --- |
| `repo`、`system` | 缓存仓库 `owner/repo` 和本平台的 `NIXCACHE_SYSTEM` |
| `runId`、`runAttempt` | 本次作业的 `GITHUB_RUN_ID` 和 `GITHUB_RUN_ATTEMPT` |
| `inputId` | 从已验证的加密输入恢复的提交及锁文件标识 |

仅在 Runner 私有目录保存清单。启动 `actions/proxy` 时同时传入 `build-targets` 和 `input-id-file`。原生入口为 `nixcache proxy --build-targets <清单> --build-session <新目录>`，通过 `NIXCACHE_INPUT_ID` 接收独立核实的标识。代理使用 `nix derivation show --recursive` 的版本 4 派生图追溯输入边，只接受本轮选定的输出和可证实的依赖。登记失败时不启动构建。

Action 通过 `NIXCACHE_BUILD_SESSION` 给出私有会话目录。读取其中 `hook` 文件的内容作为本次构建的 `--option post-build-hook` 参数。按 [Nix 钩子规则](https://nix.dev/manual/nix/stable/command-ref/conf-file.html#conf-post-build-hook)，调用用户必须受信任，daemon 可用 root 身份运行该入口。只在隔离的 Runner 上启用，保护临时目录和程序文件，禁止让不受信任的代码改写。钩子只发送非阻塞的本机数据报。不要给构建命令传递签名私钥。

代理对照 Store 中的实际派生、路径和 NAR 元数据，按路径去重。会话内的 `authorized.jsonl` 保存已核准的路径和通知接收时间，仅用于本机核对，禁止公开上传或作为以后构建的授权。原有输出、无法确定归属的动态输出及漏通知路径留到收尾按目标复核。HTTP 读取入口不接收构建通知，个人代理不能开启本模式。

### 选择验收级别

调用方在发布前通过 `actions/promote` 的 `verification-reason` 传入判定原因。直接准备计划时使用 `NIXCACHE_VERIFICATION`。计划与发布记录一同保存该判定，Action 的 `verification` 输出为 `light` 或 `full`。默认完整验收，新包首次发布强制完整验收。

| 原因 | 验收 |
| --- | --- |
| `regular` 常规构建、`covered` 当日定时验收已覆盖 | 轻量 |
| `manual` 手动要求、`bootstrap` 新包、`rollout` 切换未完成 | 完整 |
| `daily` 当日首次、`catchup` 补验、`history` 历史不可用 | 完整 |

轻量验收合并所有参与发布的回执，只对任一平台标为上传且属于任一平台运行时闭包的归档按原快照去重、流式下载并校验。完整验收从空文件缓存恢复所有运行时闭包，核对内容、引用和签名。两级均不会批量下载纯构建依赖。仅在完整验收预计空间不足时清理一次性 GitHub 托管 Linux Runner 的预装工具。摘要展示级别、原因、分阶段耗时、归档数及下载量。详见 [ADR-0023](adr/0023-tier-cache-verification.md)。

### 发布或验收中断

在 Actions 重跑失败任务即可。对同一组回执，发布 Action 按以下顺序恢复。

1. 已有发布记录时直接沿用。验收始终按原清单摘要进行，生产快照提交后的 24 小时窗口不因重试延长。
2. 只有加密计划时，只读核对原清单和 GHCR 创建时间。能确认原提交已生效时补齐记录。
3. 两者都没有时，检查这组回执对应的每次发布尝试。作业被跳过或未分配 Runner 时无需凭据。已执行且失败的尝试必须各自具有匹配的加密未提交凭据，才会重新校验输入、回执和归档，准备新计划。原回执仅保留一天。

准备新计划期间失败时，Action 在提交步骤之前保存 `nixcache-preparation-failure-attempt-<尝试编号>`，保留两天。提交或回读阶段失败不会生成该凭据。历史断档、凭据缺失或不匹配、无法确认原提交、快照或必要归档过期时停止。旧运行无法追补凭据。

在互斥的自动化环境中，`nixcache promote --plan plan.json` 只准备不可变层。计划含私有数据，使用 `artifact seal plan` 加密并持久化后，才可执行一次 `nixcache publication commit --input plan.json --output publication.json`。恢复用 `publication recover`，读取材料用 `publication inspect --input publication.json --output new-directory`。这些命令绑定原始 `GITHUB_RUN_ID`。直接调用 `promote --receipt` 适用于不需要跨任务恢复的本机发布。

捕获时需提供非空的 `input-id-file`，CLI 协调发布时使用 `NIXCACHE_INPUT_ID` 和 `NIXCACHE_EXPECT_SYSTEMS`，并通过 `NIXCACHE_RECEIPT_ATTEMPTS` 核对每份回执的来源尝试。每个参与平台必须恰有一份带构建证据和独立探针的回执，首次发布也一样。工具核对本轮与已发布内容。相同哈希下的完整路径、NAR 散列、未压缩大小或引用集合冲突会拒绝整轮发布。复用早先尝试的回执时额外检查归档。输入变化、回执过时或归档失效时应整轮重建。

代理启动时从 Worker 分页读取完整的 D1 生产索引，追赶读取期间的变更，再保存独立的构建前覆盖率基线。后续未命中、命中过期（默认 300 秒）或显式刷新会同步新增、修改和删除。重叠的未命中共享一次同步，新的查询仍可立即看到新发布的路径。所有变更验签完成后才切换内存索引。服务故障或验签失败都会阻止回源。

提交后，工具按标签读回清单并核对本次写入的 SHA-256。若仍读到上一版或 404，依次等待 1、2、4 秒后重读，不重复写入。持续不一致会报错并列出预期与实读摘要。GC 在确认逻辑移除前不会删除 NAR 版本。若删除后无法确认最终账本，请先用 `gc --dry-run` 检查当前状态。

## 下载和验证

保持 `nixcache proxy --upstream https://cache.nixos.org` 在独立终端中运行。另一个终端通过回环代理下载到新的文件缓存。只想验收独立探针时加 `--probe-only`。

```fish
set destination (mktemp -d)
nixcache verify --receipt receipt.json --to "file://$destination"
```

本地代理对完整归档校验 SHA-256，续传时核对 206 的范围和长度。

## 个人设备

管理员在可信终端登录 `cf`，指定已迁移的 D1 数据库 UUID。为每台设备选择独立名称，用英文字母、数字、点、下划线和连字符，首字符不能是连字符。

```fish
set -lx NIXCACHE_D1_ID "$database_uuid"
nixcache device register laptop
nixcache device list
```

`register` 在本机生成长期有效的令牌，只在成功登记时输出一次。请私下交给对应设备，避免把输出写进日志。D1 仅保存设备名、登记时间和校验值。令牌遗失时在管理端运行 `nixcache device revoke laptop` 后重新登记。撤销会使该设备后续的 Worker 认证失败，其他设备仍可使用。普通设备无需 `cf` 或数据库权限。

每台设备在 GitHub 创建独立的经典 PAT，仅授予 `read:packages`，账号需能读目标包。核实服务地址和公钥后，只在隐藏提示里依次输入设备令牌和 PAT。两项权限都验证成功后，macOS 使用钥匙串，Linux 使用已解锁的 Secret Service 和 `secret-tool`。更换元数据服务地址后需重新登录。

```fish
set -lx NIXCACHE_REPO owner/repo
set -lx NIXCACHE_METADATA_URL https://metadata.example.org
set -lx NIXCACHE_PUBLIC_KEY "$trusted_key"
nixcache auth login
nixcache auth status
nixcache proxy --personal --trusted-key "$NIXCACHE_PUBLIC_KEY" --segments disk --partial-dir "$partial_dir" --disk-limit-mib "$limit_mib" --partial-ttl-hours "$ttl_hours"
```

通过 `--trusted-key` 提供独立核对的私有缓存公钥。官方上游使用 Nix 官方公钥。索引、签名和分段归档校验失败都会停止，不能选择回源。

包装器为每次受保护的命令分配独立的回环地址前缀 `/_runs/<标识>`，命令和构建前钩子读取同一个状态。其他命令刷新索引不会清除本次故障。退出时释放本次状态。标识不含凭据，访问仍使用本地认证。原生 CI 代理不使用这项机制。

注销会尝试删除系统凭据、撤销本地会话、清理下载残片。失败时逐项报告，重新运行 `nixcache auth logout` 可重试全部操作。

个人代理仅监听 127.0.0.1。让 Nix 的用户配置使用 `http://127.0.0.1:37515` 和 `netrc-file = /用户主目录/.cache/nixcache-proxy/owner/repo/local-37515.netrc`。仓库名小写。监听时生成的 0600 文件只含本地随机口令。用已知的缓存公钥配置信任，保留签名检查。不要把私有代理配置给所有用户。切换凭据后服务管理器需重启代理。临时代理可以向 `--personal --token-stdin` 传匿名管道，第一行是设备令牌，第二行是 GHCR PAT，仅供本次进程使用。使用同一用户的 netrc 向 `/_refresh` 发 POST 强制访问生产索引，GET `/_status` 读取会话内的归档字节计数和连接状态。

要禁止某次构建从官方缓存替代，将 Nix 的 `substituters` 整项替换为 `http://127.0.0.1:37515/private`。此入口只查询私有索引，缺包时返回 404，不向上游发送路径哈希或下载归档。Nix 仍可本地编译。也可以给代理传 `--upstream ""`，让普通入口也关闭回源。

个人代理必须明确选择 `--segments memory` 或 `--segments disk`。前者只用进程内存，后者需要同时提供绝对路径 `--partial-dir`、共享配额 `--disk-limit-mib` 和闲置保留小时数 `--partial-ttl-hours`。配额和保留小时数都是 1 到 4294967295 的整数。CI 代理仍使用普通传输。

压缩后至少 8 MiB 的归档每段 2 MiB，单文件最多 8 路，每个进程合计 16 路。每段最多重试 5 次。目录模式按整份压缩归档预留配额，在预留时清理过期残片，并优先回收空闲最久的残片。超过上限、存储不可用或相同内容正在下载时改用进程内存。完整归档校验后删除残片。

`nixcache cache clean` 清理该仓库在本机各目录的闲置残片，跳过正在下载的归档。它不清理 Nix store、索引、凭据或远端缓存。`nixcache auth logout` 注销本机凭据、结束代理会话并清理残片。退役设备还应在管理端撤销设备授权，并在 GitHub 撤销对应 PAT。两条命令都可以显式传入 `--repo owner/repo`。

## 历史报告

```fish
nixcache report overview --repo ZihanType/public-nix-ci --days 30 --html cache.html
nixcache report uploads --days 7 --json
nixcache report reuse --days 14
nixcache report retention --days 30
```

使用已登录的 `gh` 读取工作流附件。查询仓库也可用 `NIXCACHE_REPORT_REPO` 指定。加密报告在本机使用附件密钥解密，也可通过 `--backup artifact-key.age` 交互输入备份密码。

CI 在构建前记录本机已有路径，采集 Nix 复制事件，设置 `NIXCACHE_OBSERVE=true` 并把 `reuse-evidence.json` 交给捕获步骤。按北京时间、平台和用途分别统计路径数及未压缩 NAR 大小。独立探针与验收下载不参与复用率，本地已有路径不进实际复用分母，来源未知单列。报告仅包含汇总，缺失数据不会填零。模拟从空缓存回放，至少需要 14 个有完整记录的自然日，四种策略都不改变生产 GC。详见 [ADR-0021](adr/0021-query-observations-locally.md)。

## 查询与回收

```fish
nixcache list --all
nixcache list --older-than 7d
nixcache gc --retention-days 3 --dry-run --report-format human
```

`list` 使用设备令牌读取 Worker 的签名索引。GitHub Actions 使用 OIDC 读取，只输出汇总。GC 使用 D1 上传时间账本，从新增或最近续期起保留三天。恰好到期仍保留，超过期限后，仍被有效产物直接或间接引用的私有依赖继续受保护，包括相互引用的产物。保护不改写时间。下载与验收重试均不续期。

在独立的手动或定时工作流调用 [GC Action](../actions/gc/action.yml)，与构建和备份共用同一个工作流级互斥组。Worker 的 `NIXCACHE_GC_WORKFLOW_REF` 固定到该工作流在受信分支上的完整引用。作业需要 `id-token: write` 与 `packages: write`，并在包的 Manage Actions access 中确认调用仓库拥有 Admin 权限。向 Action 传入 `metadata-url`、`repo` 和 `artifact-key`。原生命令使用 `NIXCACHE_METADATA_URL`、`NIXCACHE_REPO`、Actions OIDC 和默认的 `GITHUB_TOKEN`。GC 不需要构建输入、签名密钥或 Cloudflare 管理凭据。

`--dry-run` 只预览。正式执行先在 D1 移除过期路径并登记待回收记录，再复查所有平台的存活引用和等待发布的归档。仅删除清单及归档身份匹配的受控版本。上传中断留下的孤立归档也须在 GitHub Packages 创建时间超过三天后才可回收。额外标签随同一受控版本一起删除。不会调用整包删除。默认每次最多处理 100 个版本，`--max-deletions` 可调整。中断与批次余量留待下次重试，重试确认此前已不存在的归档不重复计入删除数量或大小。完整路径、摘要与诊断只进入加密附件。

`nixcache gc --check-permissions` 只创建并删除空探测版本，不执行常规清理。它不能与 `--dry-run` 同用。删除范围由保留期控制，已移除 `purge`、单独的 Blob 删除、清理严格模式和策略选择。

## 从旧版切换

先核对全局索引、上传时间账本和归档的持久化格式。格式不变时保留缓存，等待旧工作流退出后再切换工具和回执。只有格式改变时才按 [ADR-0019](adr/0019-rebuild-only-for-storage-format-changes.md) **清空旧包、原名重建**。以下步骤仅适用于需要重建的情况。整包删除覆盖全部平台和无标签历史版本。删包后只能修复新版并完成重建，单独降级工具无法恢复数据。日常任务和故障重试不得自动删包。

1. 等待新工具发行。安排读取中断和重新构建的时间，暂停调度，确认旧构建、发布、部署和维护任务均已退出，排队中也没有旧任务。固定新版工作流使用的版本。
2. 确认新版 Worker 绑定和 D1 迁移已完成。在本机执行 `nixcache delete-package --repo owner/repo --dry-run`，核对 `target`、`owner`、包 ID、可见性、版本总数和 `versionsById` 中每个版本的标签。空列表表示该版本没有标签。标签可能包含私有对象摘要，预览内容请保留在本机，GitHub Actions 只展示统计。出现 404、归属不明、版本清单不完整或目标不符时停止。零版本或只有新初始化标记时 `confirmation` 为 `null`，跳过删除。
3. 本次架构切换的一次性删包授权仅限 `ghcr.io/zihantype/public-nix-ci-private/nix-cache`。仅在正式切换确需清空旧包且已核对目标时，单独执行 `nixcache delete-package --repo zihantype/public-nix-ci-private --confirm "$confirmation"`，其中 `$confirmation` 为本次本机预览的确认值。工具会重新核对，包、归属、可见性、版本或标签有变化时重新预览。删除和核对分属两个请求，必须一直暂停其他写入。核实旧包已删除后再继续。该授权不适用于其他包、日常作业或后续升级。
4. 对同一目标执行 `nixcache init --repo zihantype/public-nix-ci-private`。通过 `playwright-cli attach` 连接已登录的浏览器，在 GitHub Packages 核对原名包及归属。若包为公开且页面允许修改，将它设为 Private。再对同一目标执行 `nixcache init`，确认 GitHub Packages 返回 Private 且 GHCR 拒绝匿名拉取。无法改为私有或无法核实任一条件时停止，禁止改用其他包名绕过检查。
5. 用新版工作流从空缓存构建、发布并逐平台验收完整闭包。部署新版读取端，逐平台验证探针后再恢复调度。不要重跑旧工作流或混用两种格式。

移除 `registry`、`registry-kind` 和对应的环境变量，即使配置的就是 GHCR 也会报错。将旧构建 Action 改成显式调用 Nix 后执行 `actions/capture` 与 `actions/promote`。发布只写入 `cache-index`。移除发布用的 `target-tag`、`NIXCACHE_TARGET_TAG` 和 `--track-uploads`。删除 GC 的 `policy` 输入和 `--policy` 参数。

## 上传计量

给 `init`、`capture`、`promote` 和 `gc` 设置 `metrics: 'true'` 可逐次保存计量。在独立的 `if: always()` 任务中调用 `report`，传入工作流使用的任务名。构建任务名默认形如 `Build x86_64-linux`，前缀可通过 `build-prefix` 配置。

```yaml
permissions:
  actions: read
  contents: read
steps:
  - uses: ZihanType/nixcache-oci/actions/report@v11.1.0
    with:
      kind: metrics
      build-prefix: Build
      publish-job: 发布索引
```

独立初始化工作流的 `report` 使用 `kind: metrics` 和 `prepare-job: 初始化缓存`，名称与初始化任务名一致。`actions/init` 在启用计量后会自动保存各次尝试的日志，包括失败重试。回收报告使用 `gc-job`。步骤可以自由改名。

计量根据任务名和实际起止时间识别 GitHub 复用的成功任务，重试上传按实际发送量分别累计。CLI `metrics --directory logs --expected sources.json --output uploads.json` 读取每个来源子目录中的 `*.jsonl`。可选的 `sources.json` 是来源目录名到展示名称的映射。缺文件、重复请求编号或日志截断时，报告给出可证实的下限并返回失败。

## 存储盘点

`nixcache inventory --output storage.json` 只支持 GHCR，需要可枚举包版本的读取权限。先读取已提交索引，再枚举历史版本，读取 v10 索引分片和 v2 账本。全包按摘要去重，元数据计压缩后大小，归档只发 HEAD。当前索引的归档、其他可读归档、当前元数据和历史元数据分别计量。仅历史账本引用的已删除清单允许返回 404。无引用孤立对象、服务端后台保留和上传中间数据不在可观测范围。

读取最多并发八项，最多枚举两百页，每页一百个版本。单次尝试最长九十秒，临时错误额外重读至多两次。报告开始和结束时核对生产入口与版本首页。预算耗尽、对象校验失败或扫描期间版本变化都会保存部分报告并退出失败。只有读取成功且内容不同时才报告变化。

可用 `inventory --request-budget 60000` 或 `report` Action 的 `request-budget: '60000'` 调整单次统计的 HTTP 请求上限。该值必须是正整数，省略时沿用 30000 次。认证、分页、重定向、重试和最终复核共用预算，一个对象可能消耗多次请求。JSON 中的 `inventory.requests` 和 `inventory.requestBudget` 分别记录已用次数和上限。大型包可按历史用量留出余量，同时调整任务超时。上传计量不受此选项影响。
