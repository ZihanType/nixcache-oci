# 云端元数据基准

[本机对照](local-benchmark.md)和正确性回归通过后，授权的发布人员可在付费期间单独运行。此流程会写入真实临时 D1、部署 Worker、推送专属分支和建立短期 Actions 密钥。先确认账户、仓库和临时名称的归属。所有原始记录留在权限 0700 的管理机目录，不上传明文。**不要**复用生产密钥、包、数据库、域名、设备或日常工作流。

## 分工与身份

- 管理机使用本仓锁定的 cf、已验证的单账户 OAuth 身份、Git 和 gh。账户需有 Worker、D1 管理权限，能读取分析和观测。先以 `cf auth whoami`、`cf auth scopes`、`gh repo view` 在私下核对。管理端不在 Actions 运行。不要设置生产环境变量、其他 API 地址或 API 令牌。
- 测试作业只能在工具仓新建的 `bench/metadata-18-<数字>` 分支上通过 push 触发。使用独立 `.github/workflows/metadata-benchmark.yml`，单个 Linux Runner 仅能读取源码和相应附件、签发本作业 OIDC。签名受众、工作流、目标、来源、输入和真实运行号与尝试号均受 Worker 校验。其他角色均禁用。安装 Nix 使用 cachix/install-nix-action。
- 只将已复核的公开源码、对应锁文件、测试程序和模板生成的单一工作流放进临时分支。例如在权限受控的独立目录初始化空仓库，用 `git archive` 取出候选提交的 `Cargo.toml`、`Cargo.lock`、`crates`。同步 `test/` 下的 `benchmark-{cloud,job}.mjs`、`metadata-fixture.mjs`、`benchmark.py`、`cache-e2e.py`、`build_notifications.py`、`personal_proxy.py`、`streaming.py`。不要复制其他工作流或使用带有私有材料的目录。首次推送前通过 `git ls-remote` 及 `gh secret list` 检查分支和专属密钥名都未占用。首次推送对该完整 ref 使用期望为空的租约，后续只允许快进。

## 建立独立起点

按本机对照说明分别构建两版 Rust Worker，核对实际 Git 提交和干净源码、同版迁移、正式 Wasm 与加载器。先完成不带 OIDC 的 Linux 编译。模板 `compile` 固定 v12.0.1 源码和当前候选源码，使用 stable、锁文件和 test-ghcr。Linux 工具二进制及 SHA-256 来自对应成功作业，同一任务重复使用时务必核对摘要。可选 `tuning` 在临时编译目录只调整复用客户端，保留原发布并发和云端上限。小批为 4 项、3 ms、3 批在途，对照组为 6 项、5 ms、2 批在途，当前候选为 6 项、5 ms、4 批在途。

以下 fish 示例从候选根目录执行。`$stage` 指独立临时仓库，`$v12` 指 v12.0.1 源码树。日期加时间仅用于选取本次唯一后缀。若跨日仍用同一个后缀。

```fish
umask 077
set root (realpath (mktemp -d))
set stamp (date -u +%Y%m%d%H%M%S)
set branch bench/metadata-18-$stamp
set workflow "$stage/.github/workflows/metadata-benchmark.yml"
mkdir -p "$stage/.github/workflows"
node test/benchmark-cloud.mjs "$stamp" compile > "$workflow"
actionlint "$workflow"
# 核对临时树，在专属分支提交推送，等待编译通过。
nix-store --generate-binary-cache-key benchmark-18-1 "$root/secret" "$root/public"
openssl rand -base64 32 > "$root/artifact"
openssl rand -base64 32 > "$root/cipher"
openssl rand -hex 16 > "$root/nonce"
node test/benchmark-deploy.mjs create "$root/v12" "$v12/crates/nixcache-worker" "$branch"
and node test/benchmark-deploy.mjs deploy "$root/v12"
and node test/benchmark-deploy.mjs verify "$root/v12"
```

脚本要求目录不存在、同名数据库和脚本清单为空，按 `nixcache-metadata-benchmark` 单独建库，记录创建时间和 UUID。两版均提示使用北美东部区域，保留实际落点。独立配置使用 `build/worker/shim.mjs`，不启用测试模式或 JWKS 模拟。预检正式入口的 Wasm、绑定、部署计划和迁移，核对全部待应用脚本，迁移后检查无待应用项。部署前再次确认没有同名脚本，只允许预构建且禁止自动创建其他资源。回读唯一版本、脚本身份、绑定、公钥和域名，确认无预览、无外发、查询参数隐藏、日志持久化 100% 和追踪持久化 10%。匿名 POST 到 `/v1/index` 应返回 401。任一检查失败先保留创建记录、核查归属，不覆盖或自动删除同名服务。

若本次迁移已完成，部署在脚本出现前中断，重新核对账户、创建记录、数据库时间与 UUID、已完成的迁移和同名脚本空清单。可用 `node test/benchmark-deploy.mjs resume "$folder"` 再次预检，保持原构建和绑定。已有同名脚本、归属不明确或存在待迁移项时不能续跑。

只在首次建立基准时向刚确认空闲的专用 Actions 密钥写入本次测试材料。不要在终端打印内容。示例使用 jq 把换行从文件尾去掉，所有密钥仅通过标准输入交给 gh。

```fish
set temporary_key NCW_BENCHMARK_18_$stamp
jq -n --rawfile secret "$root/secret" --rawfile public "$root/public" \
    --rawfile artifact "$root/artifact" --rawfile cipher "$root/cipher" \
    --rawfile nonce "$root/nonce" --slurpfile target "$root/v12/created.json" \
    '{secret:$secret,public:$public,artifact:$artifact,cipher:$cipher,nonce:$nonce,origin:$target[0].origin}
     | map_values(rtrimstr("\n"))' > "$root/credential"
gh secret set "$temporary_key" < "$root/credential"
```

## 样本与复查

先以本机报告中同规模、同变化率的模式填入受保护的 `$root/plan.json`。例如 `{"baseline":{"x86_64-linux/2500/0/false":{"requests":837,"queries":10107,"rowsRead":46730,"rowsWritten":5020}}}`。候选键为 `candidate`。最后一项表示是否为种子，复用参数实验沿用原计划。没有预估的项保留未知。记录构建 SHA、Linux 二进制摘要、首报时刻、复查时刻和实际运行清单。

每次渲染一个样本。从受信编译结果核对 SHA-256。首轮 `$previous` 为 `-`，`$previous_attempt` 填 1，变化率 0，完整发布并加密保存真实回执和模拟归档。仅成功后使用上一轮的真实运行和尝试号启动下一轮。每轮要推送独立提交，在前次作业结束后才启动。两版均从空库依次执行种子、相同次数的完全命中、一次增量。每个真实运行的新探针会增加一个索引项，下一轮始终恢复上一轮的累积归档和最初的种子回执。增量发布过的路径已经进入索引，不能重算为下一轮同一增量。重跑与失败样本单列，有部分发布时从全新起点重做配对。

```fish
node test/benchmark-cloud.mjs "$stamp" baseline 2500 0 "$previous" "$compile_run" "$sha256" "$previous_attempt" > "$workflow"
actionlint "$workflow"
# 审核提交并推送，完成后保存本次实际运行与尝试。
set folder "$root/v12"
set dir "$folder/$run-$attempt"
mkdir "$dir"
gh run view "$run" --attempt "$attempt" --json databaseId,status,conclusion,event,headBranch,headSha,attempt,createdAt,updatedAt,jobs > "$dir/job.json"
gh run download "$run" --name "benchmark-report-$attempt" --dir "$dir"
node test/benchmark-measure.mjs "$folder" "$run" "$attempt" baseline
# 按分析延迟等待后再执行同一条采集命令，必要时继续复查。
```

构建、关轮、续期、冻结、轻量验收复用真实 Nix 端到端程序。云端只接受 HTTPS 基准地址。测试程序和模拟注册表同机，归档正文不经过 Worker。与本机计时口径一致，提前实现本机 Nix 输入，暖轮预签业务路径。每 100 条为一组，增量 1% 只改一个根。输入种子不依赖运行编号。真实探针随运行变化，配对时逐项对照其余业务路径、签名、引用、NAR 与清单身份。平台收尾从 Nix 退出到会话回执写成，续期和冻结从收到回执算到快照写成，轻量验收算至验证完成。云端不重复计时外独立 Store 复制，跨机验签由本机回归覆盖。回环 GHCR、Packages、官方缓存和回执传输的时间不能代表真实网络。

单个样本作业上限 60 分钟，覆盖本机大规模样本约 16 分钟的三倍，并留出 Nix 安装和附件交付时间。单个子进程输出流最多 16 MiB，溢出时作业失败。脱敏后只在加密诊断中保留末尾 8,192 个字符，原始计量另存。作业超时或未生成附件须单列失败，禁止按上限代填耗时。

附件只上传独立密钥认证加密后的 `report.bin`，保留一天。二进制快照按原字节保存为 Base64，另核对 SHA-256。跨轮恢复核对密钥、版本、真实运行与尝试、规模及验收状态。每次采集以样本起止向外对齐至整秒，按左闭右开窗口获取 GraphQL 项目与账户的请求量、CPU P50 / P99、D1 读写查询及读写行。记录采样间隔、受保护的调用与追踪样本、按路由的计数与 CPU、独立存储快照及 [ABR 字节参考值](usage.md#观测参考量)。不同时间采集到的累积存储不能算作单次写入量。CPU 分位数不能证明每次都在 10 ms 内。按请求计的日志、客户端记录和分析平台统计分列，不能相加。旧版没有逐请求 D1 头，候选版的 `/v1/renew` 与整段核对和续期分开计。

管理机沿用正式部署只读请求的 30 秒超时。每次取 100 条日志和追踪作诊断，保留 64 MiB 结果缓冲，不能当作完整调用数。请求分组取 50 条，约为端点数的两倍，满页时只供参考。CPU 联合分组取 500 条，缓冲上限 16 MiB，满页拒绝推算分位数。D1 存储最多取一页 100 个库，满页时账户合计未知。以上为本机采集保护值。超时或缓冲溢出须保留失败记录并按相同窗口重查，禁止解析截断响应。

D1 同窗复查与客户端仍有差异时，单独以相同数据库和起止时间查询 `d1AnalyticsAdaptiveGroups`，用 `dimensions { datetimeMinute }` 逐分钟核对查询次数和读写行合计。确认没有漏页、采样或混入其他时间窗口，保留原始汇总和分组结果，注明采集时刻及差异。无法归因的结果只作参考，不按数值高低选择读数，也不能把两份计量相加。

临时脚本刚部署时，分析中的名称可能暂未归属。每次保留按脚本名和按已核实版本筛选的两份原始分组。当且仅当名称筛选返回空数组且版本分组唯一、回显版本完全匹配时，用版本组核对项目请求量与 CPU。首报与复查分别记录 `firstWorkerSource` 和 `workerSource`，选用同一组的采样间隔。两组禁止相加，账户和调用日志也不能填补项目缺值。版本查询最多取两组以识别非唯一返回。

汇总保留实际起止毫秒用于阶段耗时和往返时延。客户端请求与 D1 合计（包括各路由）按同一左闭右开整秒窗口核对。对应的 `discrepancy` 为项目云端减客户端，保留正负及未知值。与事前计划的绝对差和相对差另列在 `difference`。仅出现在一侧的路由保留另一侧的未知值，不能据相等的总请求数认定归因完整。

回读固定窗口后运行 `node test/benchmark-cpu.mjs "$folder"`。以调用日志按路径和 CPU 整数毫秒联合分组，核对每条路径的合计、采样间隔与同窗总数。按累计计数首次达到相应百分比的值计算 P50 / P99。超过 10 ms 与恰为 10 ms 分列。少数毫秒桶的占比受整数精度限制，不能据此证明每次均满足免费 CPU 限制。将 CPU 与客户端往返、排队和跨请求总耗时区分开。并行请求的累计等待不能用作整轮耗时。日志未采样、分组完整也不能消除 GraphQL 采样或缺少追踪的限制。

## 换版与清理

确认当前版本的作业已结束、样本和至少两次独立固定窗口读数都已保存，核对实际部署版本后，用 `node test/benchmark-deploy.mjs cleanup "$root/v12"` 清理。该命令只处理本次创建且身份、时间、版本与绑定匹配的资源，清理后复查两个清单。若服务或清单有异，先停止并调查。

按相同过程创建 `$root/candidate`，改用候选 Worker 路径，保持同一临时签名、网址、输入种子和观测设置。候选常规样本使用 `candidate`。正式配对完成后，在相同业务输入、相同变化率和完整累积归档下另测参数。保留增量已加入的额外路径和各轮新增探针，调参结果单独比较。先复测当前参数，再试 `compact` 和 `narrow` 及其实际编译编号和摘要，选定参数后复测相同暖负载。采集时三者均用 `candidate`。

运行 `node test/benchmark-summary.mjs "$root"`，也可附加 `v12` 或 `candidate` 在清理前复核单版。双版核对至少需要一份成功的旧版作业，每份旧版样本都必须能找到业务输入、变化条件和初始覆盖相同的候选样本。依据各次回执去重核对累计路径、每个探针的正文和清单。若在窗口外另有初始索引条数证据，可在版本目录中以 `before-<上一运行号>.json` 保存 `at`（Unix 毫秒）与 `paths`，首轮上一运行号用 `-`。汇总会复核这些初始条数。无附件的失败或取消仍保留作业记录，按实际运行与尝试单列。对应下一次成功样本须提供失败结束后、下一统计窗口前的独立索引条数，未核对时列入待查。成功作业缺附件不通过。每份暖轮附件还要逐字匹配最初种子回执，累计新增路径数应与上传数相同。私下核对 `summary.json`、单个失败、首报与复查差异、旁路流量、各路由计量及日常预算。缺少关键计量列 `pending` 并阻止通过。抽样、未归因差额或缺失独立客户端计量均列 `reference`。即使 `complete` 也不代表正式额度验收通过。

完成后清理候选云端资源，删除本次新建的专属密钥。先确认临时分支所有作业均已终止，再按以下步骤精确清理。

```fish
gh secret delete "$temporary_key"
gh cache list --ref "refs/heads/$branch"
gh cache delete --all --ref "refs/heads/$branch" --succeed-on-no-caches
gh cache list --ref "refs/heads/$branch"
git -C "$stage" push origin --delete "$branch"
```

保留两版构建来源、迁移校验、部署回读及清理证明、原始密文和本机解密材料。禁止提交私有目录、导出完整遥测或在公开报告中列出账户和资源标识、私有路径、输入或密钥。
