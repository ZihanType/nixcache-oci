# nixcache-metadata

这个 Rust Worker 在认证后管理 D1 中的全局生产索引和上传时间账本。每个实例绑定独立的 `nixcache-metadata` 数据库和一个目标缓存包。按 [ADR-0028](../../docs/adr/0028-store-cache-metadata-in-d1.md)，归档由原生工具直连 GHCR。Worker 不使用 GHCR PAT、签名私钥、附件密钥或归档正文。

## 验证本地读取

在本目录使用 Rust stable、`wasm32-unknown-unknown` 标准库、Clang、LLVM 和 Node.js 26。以下命令使用 fish。通过 `cargo metadata` 取得本机设置的构建目录。

```fish
cargo install --locked worker-build --version 0.9.0
cargo build --locked -p nixcache
set target (cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
npm ci
env CC_wasm32_unknown_unknown=clang AR_wasm32_unknown_unknown=llvm-ar npm run build
env NIXCACHE_BIN="$target/debug/nixcache" npm test
```

`worker-build` 编译 Wasm，`cf build` 经 Cloudflare Vite 插件装配。测试使用随机数据库 UUID 和临时目录，通过 [cf d1 migrations apply](https://developers.cloudflare.com/d1/reference/migrations/) 显式指定 `--local`，应用本目录的 `migrations/`。然后启动 `cf dev --mode test`，只在回环地址服务。测试密钥按次生成，只有测试入口模拟 GitHub 的公钥地址。无需 Cloudflare 凭据、真实仓库令牌或远端资源。

## 部署

使用[通用部署 Action](../../actions/worker/action.yml)及[操作手册](../../docs/operations.md#部署元数据服务)。编译 Wasm 并安装锁定依赖后，在仓库根目录执行 `node test/worker-preflight.mjs`。预检使用临时 UUID、隔离本地 D1 和公开测试绑定。生产部署不传入测试 JWKS、访问 GHCR 的凭据或任何私钥。

## 接入受信工作流

普通构建作业赋予 `id-token: write`，使用 GitHub 提供的 [OIDC 令牌请求地址和作业凭据](https://docs.github.com/en/actions/reference/security/oidc)。部署与数据库管理凭据留在独立部署作业。下表中 Worker 侧变量由 `cloudflare.config.ts` 装配。

| 配置 | 所在位置 | 用途 |
| --- | --- | --- |
| `NIXCACHE_D1_ID` | Worker | 已单独创建的数据库 UUID，绑定名为 `DB` |
| `NIXCACHE_WORKFLOW_REF` | Worker | 受信工作流的完整引用，如 `owner/ci/.github/workflows/build.yml@refs/heads/main` |
| `NIXCACHE_REPAIR_WORKFLOW_REF` | Worker | 单独复核缺失的工作流完整引用，如 `owner/ci/.github/workflows/repair.yml@refs/heads/main`，只允许受信的 `workflow_run` 事件 |
| `NIXCACHE_GC_WORKFLOW_REF` | Worker | 回收专用工作流的完整引用，如 `owner/ci/.github/workflows/gc.yml@refs/heads/main`。未配置时拒绝回收 |
| `NIXCACHE_BACKUP_WORKFLOW_REFS` | Worker | 允许在 GC 后、手动或迁移前备份的工作流完整引用 JSON 数组 |
| `NIXCACHE_REPORT_WORKFLOW_REF` | Worker | 只读盘点工作流的完整引用，如 `owner/ci/.github/workflows/report.yml@refs/heads/main`。与构建及回收工作流分开 |
| `NIXCACHE_REPO` | 两端 | 目标缓存仓库，使用小写 `owner/repo` |
| `NIXCACHE_PUBLIC_KEY` | 两端 | 固定的 Nix 缓存签名公钥。发布方从私钥推导公钥并核对，Worker 和只读代理分别验签 |
| 代理 Action 的 `signing-key` | 发布作业 | 通过标准输入交给原生构建代理，排空并收尾后删除临时密钥文件 |
| `NIXCACHE_SOURCE_REFS` | Worker | 允许上传的私有来源分支，如 `["refs/heads/main"]`。默认为 `[]`，public-nix-ci 维持此默认值 |
| `NIXCACHE_METADATA_URL` | 原生工具 | Worker 的 HTTPS 源地址，本地测试可使用 HTTP 回环地址 |
| `NIXCACHE_INPUT_ID_FILE` | 原生工具 | 已核实的本轮输入标识文件，各平台读取相同内容。也可传 `--input-id-file` |
| `NIXCACHE_SOURCE_REF` | 原生工具 | 由受信作业核实的私有配置来源分支。启用限制时必填 |

公共工作流的 `workflow_ref` 不能证明私有配置来源。工作流先核实私有检出和锁文件，启用来源限制时还须核实该提交属于指定分支。原生工具请求的受众绑定服务地址、用途、缓存目标、Run ID、Run Attempt、输入摘要及来源。服务使用 [GitHub 公钥](https://token.actions.githubusercontent.com/.well-known/openid-configuration) 验签，检查时效、仓库、工作流、事件、轮次与受众。首个受信请求在 D1 固定本轮输入与来源。其他平台用新令牌请求也必须一致。私有来源分支策略不改变自动恢复或每日验收的历史范围。

`nixcache metadata` 只报告条目数。空索引输出 `{"entries":0}`，身份被拒绝和服务故障都以非零状态退出，分别报告固定错误。公开日志不包含服务响应、私有输入、路径、摘要或凭据。

## 读取协议

原生 `MetadataClient::from_actions` 保持本轮身份与 HTTP 连接池。`index()` 以 `read` 用途请求短期令牌，向 `POST /v1/index` 发送 Bearer 令牌和 JSON 格式的 `IndexRequest`。请求中的 `identity` 绑定本轮输入，`after` 为不包含在本页中的 Store 哈希游标，`limit` 每页上限为 64。客户端核对顺序并取得完整的 `ProductionIndex`。单路径补查通过 `POST /v1/lookup`，哈希仅放入请求正文。只有 200 和有效响应可用于判断缺包。双方共享 [Rust 类型](../nixcache-core/src/metadata.rs)。

[个人设备](../../docs/operations.md#个人设备)使用独立的长期只读令牌。请求中的 `identity` 只含 `repo`，Worker 通过 `read_devices` 检查校验值。设备不具备写入权限，管理员通过本机 `cf` 直接管理 D1。

代理记录全量首页的 `cursor`，读取完整索引后调用 `POST /v1/changes` 追赶增量。`after` 是已经处理的版本号，每个哈希只保留最后一次变更。删除时条目为 `null`。`more` 为真时按最后版本继续翻页。全部验签通过后代理一次性应用变更并提交游标。

## 受信 CI 发布产物

在已初始化的私有包上，受信工作流设置 `NIXCACHE_METADATA_URL`、`NIXCACHE_INPUT_ID_FILE`、`NIXCACHE_REPO` 和 `NIXCACHE_PUBLIC_KEY`，并把作业包令牌传入 `GITHUB_TOKEN`。发布作业需要 `packages: write`，读取作业只需 `packages: read`。两者分别通过 OIDC 获取所需的元数据身份。

原生构建代理只为已登记的派生图、成功根产物及其闭包和本轮专用验收探针签名。客户端确认包私有且拒绝匿名访问，再用 `publish` 身份预检内容与信任根。新条目由原生客户端签名、直传 GHCR，再流式下载核对压缩归档和未压缩 NAR。下载已校验实际大小，上传后无需再为这份正文发送 HEAD。客户端按标签核实受控清单，首次创建后必须回读并核对实际摘要及归档绑定。读不到清单时停止发布。若另一台机器先发布了不同压缩版本，客户端只读复核胜出版本，不补写已发布条目的缺失清单。

Worker 验签并核对运行依赖，在一次 D1 事务内登记生产索引、引用、归档、上传时间和发布操作。已发布条目返回 Unix 秒表示的保留起点和三天截止时间。重试或复用同一内容都不会刷新时间。

运行依赖未就绪时，发布接口返回 `{"pending":true}`。归档和签名已核实，读取方仍查不到这个路径。相同 Run ID、Run Attempt 和输入的其他作业补齐依赖后，等待方和满足条件的引用环会一起生效，三天保留期从生效时开始计算。私有路径在收尾时应已能通过读取接口核实。

带有效官方签名且与本地内容一致的产物免传。仅有第三方签名时，工具匿名查询官方缓存，查询或验签失败继续私有上传。已验签内容冲突会使本轮失败。官方证明由 Worker 用固定公钥复核，运行依赖齐备后可供其他产物引用。它不进入私有生产索引。平台回执保留每条官方路径的未压缩 NAR 散列、大小、引用与签名，供离线复核。

读取作业以相同元数据配置运行 `nixcache proxy`，无需签名私钥。启动时取得并核对全量索引，未命中时合并并发查询并同步增量。使用回环地址的 `/private` 入口只读取私有包。归档始终从 GHCR 直接下载。

全部平台收尾完成时调用 `nixcache publish-close`。取消整轮或无法核实回执来源时使用 `nixcache publish-close --cancel`。`POST /v1/publish-cancel` 使用独立的 `cancel` 用途，关闭授权并拒绝迟到的续期。重复关闭或取消均不会刷新时间，也不会撤销已经生效的发布或续期。强制停止导致无法关闭时，重跑会封存早先尝试，其他运行也无法接手。等待记录最长保留三天，到期后由后续轮次清理。

收尾作业运行 `nixcache publish-status` 核对整轮冲突，冲突时命令以非零状态退出。可加 `--diagnostics "$private_file"` 保存最多 16 组双方指纹。只允许新建私有文件，禁止写入公开日志。需要保存时按诊断附件流程加密。

## 在构建期间发布

[代理 Action](../../actions/proxy/action.yml) 的 `start` 操作需要 `repo`、`input-id-file`、`metadata-url` 和 `public-key`。同时传入 `build-targets` 与 `signing-key` 才启用后台上传。作业需有 `id-token: write` 和 `packages: write`。仍由本机同一个进程提供只读 HTTP 入口，个人代理不接受这些构建参数。

构建作业先在本机以 `nix build --dry-run --offline --no-link --json` 取得每个目标的 `drvPath` 和选定的 `outputs`。将此数组作为 `targets`，与 `repo`、`system`、`runId`、`runAttempt`、`inputId` 写入私有 JSON 文件。其中标识字段使用字符串，输入标识必须与已核实的输入文件内容相同。代理登记派生图，构建期间只为图内已实现的选定输出及其源码签名。

通知空闲时，代理提前核对图内本机已有、与已验签索引一致的私有产物，并登记没有其他运行依赖的官方证明。收到通知后，代理核实实际输出并沿 Nix 的运行引用核对依赖。图外引用只有在本机已有官方签名且验签通过时才能提前登记，不能触发外部查询、私有签名或归档上传。复用登记和官方证明单独排队，避免等待大归档。收尾仍从本轮登记图和实际闭包逐路径复核。

代理排空后台队列后同步生产索引增量，并对照本轮已生效的裁定检查完整 Store 路径、原始 NAR 摘要、大小和引用。私有条目仍与已验签索引一致，具备 Worker 确认的归档、受控清单摘要和保留依据时，直接沿用本轮结果。官方路径须有与本机内容一致的有效官方证明。只有索引命中或下载记录时仍要向 Worker 登记。待发布、遗漏、暂时失败及证据已变化的路径在收尾补漏，不能补齐则不出具完整回执。

当前尝试的已有归档统一在快照验收时按摘要跨平台核对。已隔离条目不能作为新产物的就绪依据。尚未确证的缺失可能在新产物发布和整轮续期后才被发现，构建取消还可能跳过这次检查。发现缺失时验收失败，先前的发布和续期保留，独立修复作业使用加密诊断复核。沿用旧尝试的回执仍须在续期前逐份检查原归档和清单。

应用增量迁移 `0013_reuse_batches.sql` 后，构建代理以 `publish` 用途向 `POST /v1/reuse` 发送本轮身份和有序预检项。批次标识是按共享协议序列化全部预检项所得的 SHA-256 摘要，服务端重新计算并核对。运行编号、尝试编号和批次标识共同去重。每批只需一次身份核对和一次集合查询。Worker 核实固定公钥、完整内容指纹及签名，返回每项的生产条目和保留依据、官方证明、同轮等待状态或相应错误。

Worker 在写事务中确认本轮仍开放、私有索引版本或官方签名仍相同，再把本批核实成功的路径合写为一条记录。原批次重放时，如果其他机器已发布其中缺失的路径，客户端仅对新增或变更的命中项单独复核并登记，保留原批次。未命中项可单独补漏，待发布项需在依赖就绪后复查。冲突单独留存诊断并使整轮失败，其余正常项仍可登记。权限不足和服务故障不会授权新上传。批次明细与发布操作按同一重试窗口清理，不进入备份。续期时核对私有索引版本，沿用回执时另取对应旧尝试的已核实路径交集。

私有会话文件 `reconciliation.json` 按 Store 哈希列出收尾时在内存复用的路径 `memory`、远端复核路径 `remote` 及其中的补漏路径 `fallback`。范围包含独立探针。该文件只用于观测，请勿公开。回执分别保留本机上传事实和生产索引选定的条目。两台机器竞争发布时，实际发送量仍按各自的请求体日志统计。

Action 将 `NIXCACHE_BUILD_SESSION` 和禁用未命中缓存的 Nix 配置留给后续步骤。构建调用在同一次 `nix build` 中通过 `--option post-build-hook` 使用会话目录中 `hook` 文件指定的路径。钩子只向独立的本机套接字发送非阻塞通知。Nix 签名私钥从标准输入交给代理，用于签名的临时文件仅限本人读取，排空后删除。

即使构建失败，也要在同一代理仍运行时执行[收尾 Action](../../actions/capture/action.yml)，之后再运行 `stop`。收尾命令 `nixcache capture --build-session "$NIXCACHE_BUILD_SESSION" --build-json "$report" --output-receipt "$receipt"` 会自动排空后台上传并按已登记的目标补漏。不要提前单独执行 `drain`，否则代理会释放签名密钥。构建成功时传入原始 `nix build --json` 数组，失败时传入 `{"failedBuild":["/nix/store/…drv"]}`，列出本轮登记的全部目标派生。暂时故障会重试，持续中断记为待补漏，签名或内容错误使排空失败。私有会话目录中的 `stream.jsonl` 保留每条路径的上传摘要和时间，`drained.json` 汇总排空窗口和各状态数量。待发布不代表已经可读。这些文件不能用于授权路径，禁止公开上传。作业上传字节单独记入 `nixcache-uploads/stream.jsonl`。

平台回执保留来源尝试、构建结果、探针、私有发布凭据和逐路径来源。只有依赖时会明确报告没有成功根产物。失败且没有任何可发布路径时不出具回执。Action 使用 `NIXCACHE_ARTIFACT_KEY` 加密回执，按平台和尝试编号命名，保留两天。

[整轮收尾 Action](../../actions/finish/action.yml) 先关闭本轮发布授权，再按 `NIXCACHE_RECEIPT_ATTEMPTS` 指定的来源尝试下载各平台回执。它运行 `nixcache finish-round --receipts-dir "$receipts" --output "$round" --diagnostics "$conflicts"` 核对冲突、原始输入、签名与生产条目。沿用旧回执时，以 Worker 给出的 UTC 秒核实签发不足两天，重新核实私有归档的受控清单、摘要和正文大小，再按平台向 `POST /v1/registered` 核对同一运行、原尝试和输入下的全部私有登记。缺失的证明不会用同一运行其他尝试的操作来补齐。冲突或失效回执会使整轮失败，其他有效回执仍交给验收。收尾作业只需要读取包和签发 OIDC 令牌的权限，不需要 Nix 签名私钥。

`POST /v1/renew` 在同一事务内复核旧回执与原有效登记的交集，再合并本轮已成功发布或登记复用的私有路径，包括中断后没交付回执的平台。沿私有和官方引用递归去重，以同一 UTC 秒刷新全部可达私有路径的保留期限，保留首次添加时间。等待依赖、已隔离和仅有冲突记录的路径均不能成为续期根。每轮只能提交同一续期请求，重复提交返回原始时刻。只读重试直接沿用原快照，不执行续期。

## 冻结与只读验收

应用迁移 `0008_verification.sql` 后，`POST /v1/freeze` 仅允许当轮收尾完成后固定一次快照摘要。D1 只保留轮次、摘要、首次冻结时间与状态。原始回执、构建输入、归档来源和验收级别由[冻结 Action](../../actions/freeze/action.yml)认证加密，作为同次运行的附件保留两天。

`POST /v1/verify` 独立校验只读用途的 OIDC 令牌，核对原输入、来源、续期时间及摘要。首次冻结后 24 小时内可从同次运行的后续尝试恢复，既不登记新轮次也不刷新保留时间。验收只读取原归档。材料失效或归档丢失时重新构建。详见[操作手册](../../docs/operations.md#冻结和重试)。

## 传播缓存隔离

应用迁移 `0016_dependency_isolation.sql` 时会补齐既有故障的反向引用。确认新增故障时，Worker 从跨平台共用该归档的路径出发，遍历私有和官方引用边，按路径与归档去重。读取、复用预检和发布只查询可见的依赖，保留账本及原始引用继续用于回收。首次撤下和最后一处缺失修复时更新路径的增量游标。

只有独立修复身份可向 `POST /v1/repair` 提交解除请求。原生工具先复核原始正文、压缩归档和清单，Worker 再核对当前签名条目、归档身份、原冻结记录和故障来源。解除操作只移除同一归档造成的隔离。见[独立复核缺失归档](../../docs/operations.md#独立复核缺失归档)。

迁移 `0019_snapshot_retry.sql` 在首次隔离时把验收尝试绑定到原冻结记录。只有独立修复身份可以通过 `POST /v1/retries` 取得窗口内已解除全部原故障的候选，再以 `POST /v1/repair` 的 `claim_retry` 原子领取调度机会。领取时间不刷新冻结时间。并发领取只有一次成功，旧任务不会随备份恢复。原运行的复验只使用 `POST /v1/verify`。

## 受信构建补传正文

迁移 `0017_archive_restore.sql` 为逐项和批量发布预检提供隔离依据，仅向有发布权的作业返回。只有自身正文已确证缺失、原签名指纹匹配的路径可以补传。仅受依赖影响的路径等待缺口消失。Worker 在同一事务中核对当前构建轮次、原归档、隔离版本与新签名，关闭后的请求不能生效。普通发布请求不能解除隔离。

补回原压缩正文时，清除这份归档造成的隔离，保留原条目和账本，参与本轮正常续期。压缩字节不同时，独立核实新归档并保留条目添加时间。按原归档重算跨平台引用及引用环，共用旧归档的其他路径和有其他缺口的分支继续隐藏。无引用的旧归档进入正常回收。原验收快照始终使用原归档。

## 三天保留和回收

`POST /v1/gc` 只接受独立回收工作流的手动和定时运行。受众用途为 `gc`，绑定服务地址、缓存仓库、Run ID 和 Run Attempt。维护身份不读写构建输入，不受私有来源分支配置影响。Worker 不调度任务，也不接受 GitHub 包令牌。

按 [ADR-0032](../../docs/adr/0032-protect-reachable-private-dependencies.md)，本轮使用 Worker 给出的固定 UTC 秒。D1 从所有尚在保留期的条目沿私有和官方引用递归保护私有依赖，恰好满三天仍保留。预览只读。逻辑移除时重新计算受保护集合，生产索引、引用、账本、增量删除游标和待回收记录在同一个事务中更新。中断后的下轮重新核实当前引用，成功重新发布会撤销旧待回收记录。恢复元数据时清空 `pending_reclaims`，重新核对存活引用与实际归档后再开放 GC。

超过三天的操作明细随日常 GC 清理。计时从轮次登记、迁移和关闭三者中最晚的时刻开始，覆盖独立回执的两天期限和额外一天的重试余量。每次最多处理最早的 24 轮，相当于每四小时调度一次时四天的常规积压。强制取消而未关闭的旧轮次也需封存。保留轮次、输入和原续期记录，清理明细不会恢复发布权。GC 汇总和加密的 `operationCleanup` 事件单列本次清理语句及触发器的 D1 读写行，已计入 GC 请求总量。

原生工具从 GHCR 和 GitHub Packages 核实归档、版本和孤立清单的创建时间，按受控版本删除。D1 复核时保护其他平台仍在使用或尚在等待依赖的归档。版本删除后，原生工具再次检查包版本列表，确认后才登记结果。已不存在的版本不计入本次删除量。完整使用说明见[查询与回收](../../docs/operations.md#查询与回收)。

## 备份和恢复

`NIXCACHE_BACKUP_WORKFLOW_REFS` 指定允许导出备份的工作流引用数组。部署前确认没有正在进行的恢复。发现 `NIXCACHE_MAINTENANCE` 时禁止继续部署。备份分页包含受影响路径和故障归档的确认依据。恢复须先写入完整签名引用，再从故障归档重新计算隔离范围。具体步骤见[恢复手册](../../docs/recovery.md)。

## 本地发布验证

按上文构建本地 Worker 后，在仓库根目录运行以下 fish 命令。它使用真实 Nix、临时签名密钥、回环 GHCR 与本地 D1，验证并发提交、响应丢失、中断、签名与内容冲突，以及独立空 Store 的复制和验签。

```fish
cargo build --locked -p nixcache --features test-ghcr
and set target (cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
and env NIXCACHE_BIN="$target/debug/nixcache" node test/device.mjs
and env NIXCACHE_BIN="$target/debug/nixcache" node test/publish-one.mjs
and env NIXCACHE_BIN="$target/debug/nixcache" node test/publish-closure.mjs
and env NIXCACHE_BIN="$target/debug/nixcache" node test/streaming.mjs
and env NIXCACHE_BIN="$target/debug/nixcache" node test/isolation.mjs
and env NIXCACHE_BIN="$target/debug/nixcache" node test/test-retention.mjs
and env NIXCACHE_BIN="$target/debug/nixcache" node test/recovery.mjs
```

闭包验证使用独立 Store 测试跨机接手和取消后的读取。Nix 的整组 `copy` 会拒绝引用环，因此环形样例单独登记在临时 Store，逐路径从只读代理验签、下载和恢复。完整验收、只读重试及灾后验收都逐路径恢复环和依赖环的路径，逐一比对签名、NAR 大小和恢复后的内容散列。官方样例使用实际签名的路径元数据，查询地址在测试构建中固定为回环服务。

单独检查暖构建时，将原生 Nix 放在测试进程 PATH 首位，按上文设置 `NIXCACHE_BIN`，运行 `node --test --test-name-pattern '暖平台只登记一次' test/streaming.mjs`。测试先发布一个根和八份依赖，然后分别重复构建、只改根产物、让根构建失败，最后模拟新产物发布后旧依赖的归档丢失。每组输出平台与统一验收的请求数、实际传输字节、捕获条数和各阶段毫秒数。启动从登记目标算起，收尾从 Nix 退出算到会话写成回执，回执传输包含加密及回环 HTTP 上传和下载。验收以原快照核对归档和探针。回环数据不能用于推断托管 Runner 或真实 GHCR 的耗时。

### 构建期间的并发和合批依据

在 Apple Silicon 上运行 `test/streaming.mjs`，使用真实 Nix、调试版原生客户端、本地 Wasm Worker 和 D1、回环 GHCR。每组独立运行一次。共 19 个产物，含一个原始 NAR 超过 8 MiB 的受控阻塞样例、一个需在下个目标结束前取得的依赖，以及一次包含 16 份源码的突发构建。每组都丢弃第一次提交的成功响应。预检和提交逐项发送时共需 38 次请求，尚未计入重试。下表的合批结果含重交。排空从收到本机请求算起，首次可读确认从代理收到依赖通知算到提交结果通过核验，包含本次故障注入的退避时间。

| 普通归档并发 | 合批等待上限 | 预检与提交请求 | 批次往返中位数 | 首次可读确认 | 排空耗时 |
| --- | --- | --- | --- | --- | --- |
| 2 | 20 ms | 23 | 10.2 ms | 565 ms | 2223 ms |
| 3 | 5 ms | 25 | 9.4 ms | 527 ms | 1323 ms |
| 3 | 20 ms | 21 | 10.0 ms | 561 ms | 1552 ms |
| 4 | 20 ms | 18 | 11.1 ms | 563 ms | 1300 ms |

普通归档沿用导出器的 CPU 分档，最多四路。原始 NAR 达 8 MiB 的产物使用额外一路，防止单个大包占用小包传输机会。每个阶段的队列沿用一次 Store 查询的 128 条上限。新产物提交从第一项到达起最多等 20 ms 凑批，四项即发送。Worker 的 `POST /v1/batch` 只认证一次，按项核验和提交，单批至多 24 条发布 SQL，另有身份和轮次核对。某项被拒绝不影响其余有效项。客户端在同一作业身份内按读写用途分别复用短期令牌，至少提前一个请求超时窗口重新申请。这些样本的两台代理合计申请三次令牌，写代理只在建立本轮会话时进行一次包私有性检查。

本地样例使用回环网络并刻意阻塞传输。数据仅用于选择初始并发和等待窗口，不能代表生产构建时长、Cloudflare CPU、读写行数或免费额度。

### 批量登记的本地测量

`test/streaming.mjs` 在 Apple Silicon 上构建共享依赖，下一次尝试复用同样的 25 条私有路径。下表为选择批次大小时的早期基线，仅计登记请求，包括每次的身份与轮次核对。逐项对照使用同一批真实指纹和独立运行编号。读写行与查询次数取自本地 D1 实际返回的计量，排除启动、探针、续期和验收。

| 登记方式 | HTTP 请求 | D1 查询 | 读行 | 写行 |
| --- | ---: | ---: | ---: | ---: |
| 逐项预检 | 25 | 150 | 225 | 25 |
| 四项共享认证，逐项查写 | 7 | 96 | 189 | 25 |
| 每批最多六项，共享查写 | 5 | 30 | 180 | 5 |

额外用上述路径构造不同的有序批次，每组连续发送 40 次。每次均实际写入一条。每批两项、四项、六项且两批并发时，分别处理 80、160、240 条路径，D1 查询均为 240 次，读行分别为 720、1200、1680。六项一批时，单批在途共用 363 ms，两批在途共用 300 ms。两种方式的单次往返中位数分别为 8.7 和 14.7 ms，含回环签发。用 `ps` 读取本地 `workerd` 进程累计 CPU 时间之差，每次平均约 7 和 6 ms，包含本地 D1 模拟开销。该值不能替代云端 Worker CPU 计量。

在线切换使用 [`nixcache reuse-mode`](../../docs/operations.md#在线切换复用登记)。应用 `0018_reuse_policy.sql` 后，Worker 在已授权的复用请求中查询当前模式。逐项分流时仅保留轮次和请求摘要，防止重新启用后把同一请求再记一遍。该记录不能证明命中，不加入续期，随本轮操作明细过期清除。关闭授权后两条路径都拒绝迟到登记。

用原生 Nix 两次复测，每次在同一个 Worker 和临时 D1 上连续运行三次完全命中，按同一组 25 条私有路径核对回执、可读内容与保留依据。下表列出两次的实测范围，包含探针预检。分流明细取自 D1 的实际返回值，已计入逐项总量。每轮只新增独立探针，不含它的发布、续期、管理命令或验收。不同尝试的库中已有探针数和凑批时机可能不同。

| 登记模式 | HTTP 请求 | D1 查询 | 读行 | 写行 |
| --- | ---: | ---: | ---: | ---: |
| 默认批量 | 6 | 46 | 229 | 5 |
| 在线切回逐项 | 33–34 | 191–196 | 352–359 | 32–33 |
| 其中逐项分流 | 7–8 | 35–40 | 49–56 | 7–8 |
| 恢复批量 | 6 | 46 | 231 | 5 |

两次测量均排除探针和分流后，只看 25 条已发布路径，直接逐项预检与默认批量分别发出 25 和 5 次请求，执行 150 和 40 次查询，读取 300 和 195 行，写入 25 和 5 行。当前批量请求已包含在线模式和隔离核对，不能直接套用早期基线。

复用预检选用六项一批，至多两批在途。其余不足一批的请求从首项起最多等 5 ms。对照 5 和 20 ms 等待上限的各一次运行，暖轮均用五批登记，收尾分别为 534 和 547 ms，因此取较短等待。这里只用于设置本机初值，线上耗时和免费额度仍需独立验收。

### 收尾顺序和并发依据

收尾先按完整路径将互相引用的产物归成一组。外部依赖提交完成后，该组即可并发处理。每条路径仍独立验签并由 Worker 判断可读性。环内、跨机和构建期间已经登记的待发布项还会复查。某项失败时停止依赖它的分支，继续核对独立分支，最终拒发完整回执。

复用预检与新产物提交各自最多同时发送两批。一批请求受阻时，另一批可以服务独立产物。收尾至多同时处理八项，签名、压缩和发送正文另按上述普通与大归档的并发限制执行。

`test/streaming.mjs` 的共享依赖用例用真实 Nix 构建三层、每层八个产物，共用一个源码，另含独立探针。关闭通知以模拟全部补漏，先用空库，再换一次尝试复用同一批内容。以下为逐项写入时在 Apple Silicon 上移除阻塞点的调度对照。每组各跑一次，路径含独立随机输入。额外往返为回环网关给每批元数据回复增加的等待。

| 调度方式 | 额外往返 | 冷轮收尾 | 暖轮收尾 | 冷轮待发布 | 冷轮 D1 读行 | 冷轮 D1 写行 | 单条语句写入峰值 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 按路径排序，单批在途 | 0 ms | 2157 ms | 500 ms | 23 | 4469 | 749 | 410 |
| 依赖优先，两批在途 | 0 ms | 1878 ms | 542 ms | 0 | 1021 | 422 | 18 |
| 按路径排序，单批在途 | 75 ms | 3807 ms | 1029 ms | 14 | 4119 | 642 | 209 |
| 依赖优先，两批在途 | 75 ms | 2702 ms | 946 ms | 0 | 1020 | 422 | 18 |

行数只汇总本地 Worker 在发布接口调用 D1 批处理取得的 `rows_read` 与 `rows_written`。四组暖轮都写入 36 行。测试只比较同一结构下的调度开销，未模拟生产图的深度、归档大小、跨机交错与网络波动，不能据此预测整轮生产额度。
