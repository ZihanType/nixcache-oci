# 缓存操作手册

所有写入、发布与 GC 都以同一 GHCR 包为单位。使用方需要保证同一个包只有一个发布者，并让维护和发布互斥。

按[恢复手册](recovery.md)区分提交中断、单个归档损坏、索引丢失和格式不兼容。

## 配置目标和签名

- `--repo owner/repo` 指定缓存目标仓库。工具统一追加 `/nix-cache`，例如仓库名 `owner/nix-cache` 对应 `ghcr.io/owner/nix-cache/nix-cache`。查询历史报告时，`--repo` 指定承载工作流的运行仓库。
- 原生工具通过 `--github-token-file` 或 `--github-token-stdin` 读取令牌，二选一。令牌文件仅限当前用户读取。仅 `proxy --personal`、`list` 和 `metadata` 可选择 `--github-token-stored`，此时不能另传令牌或 `--registry-username`。个人代理可单独选择 `--github-token-tty`，从控制终端读取一次性令牌。此方式不能与其他来源、`--registry-username` 或 `--non-interactive` 同用。读取需要包读取权限，上传需要写权限，删除还需要包管理权限。
- 用 `--public-key` 显式提供独立核对的 Nix 公钥。构建代理还需通过 `--signing-key-file` 或 `--signing-key-stdin` 取得匹配的私钥。一次调用只能有一种凭据占用标准输入。代理 Action 使用 `public-key` 和 `signing-key`。
- 只支持私有缓存。访问前核实私有性、初始化标记和匿名拉取限制。所有需要令牌的 Action 都要传 `github-token`。下面的命令用 `$token_file`、`$artifact_file` 表示受限凭据文件路径，用 `$trusted_key` 表示可信公钥。

## 配置工作流

示例中的 `@<发行标签>` 需替换为与工具一致的完整稳定标签，先核对[发行清单](releases.md#验证与发布顺序)。构建、预热、修复、回收和重建共享工作流级互斥组。按仓库授权触发来源，核对受信工作流、调用者、输入身份和运行尝试。需要限制分支时，在调用方按远程引用核对，勿把私有分支名写入公开载荷。构建前运行 `nixcache check-scheduling --repo owner/repo --github-token-file "$token_file"`，调度暂停时停止。

两个平台在各自 Runner 并行构建。每个平台一次登记同机全部配置，共用 Store。普通提交、私有派发、手动执行和每四小时预热都走同一发布流程。定时任务还需检查当日完整验收是否成功，按[验收规则](#选择验收级别)补验。

工作流将目标仓库填入 `with.repo`，用 `with.github-token` 提供本次授权。Action 从当前作业提取并传入 `--run-repository`、`--run-id` 和 `--run-attempt`。构建代理还接收 `--job`、`--runner-name`、`--runner-os` 和 `--runner-arch`。跨步骤通过声明的输出交付会话，输入标识通过 `--input-id-file` 交付。构建轮次、回执来源尝试与当前作业尝试分别核对。

只给构建代理签名私钥。发布、初始化、修复与回收按操作分配包写入权限。验收和独立盘点只读包，上传与复用报告只需读取运行及加密附件。密钥和执行凭据仅传给实际使用的步骤。

## 初始化缓存包

每个新目标只需成功执行一次 `nixcache init --repo owner/repo --github-token-file "$token_file"`，或在独立手动工作流中使用以下步骤。所有平台共用同一个缓存包。整包删除后才需要重新初始化，日常 GC 清空条目后仍可正常发布。初始化无需签名密钥或 Nix。

```yaml
permissions:
  contents: read
  packages: write
steps:
  - name: 初始化缓存
    uses: ZihanType/nixcache-oci/actions/init@<发行标签>
    with:
      repo: owner/repo
      github-token: ${{ github.token }}
      metrics: 'true'
```

普通构建不负责建包。遇到缺包或缺初始化标记，先确认目标和权限。只有确认是新缓存或初始化未完成，才运行 [init](../actions/init/action.yml)。详见 [ADR-0038](adr/0038-return-to-ghcr-publication.md#空包初始化与提交)。

首次建包先写入 `nixcache-initialized` 标记。它的配置和唯一的内容层都引用 `{}`，不含仓库来源或构建信息。确认包私有、拒绝匿名拉取且仅有该标记后，创建空索引和账本。有生产数据时须提供 `--public-key "$trusted_key"`，Action 对应 `public-key`。已有生产快照只做校验，缺少索引层或账本时按[恢复手册](recovery.md)处理。禁止覆盖或清空旧数据。

工具从 GitHub Packages 核对归属、包名、类型和 Private 可见性，再用当前凭据读取标记、用独立匿名客户端尝试同一次拉取。首次收到 Bearer 认证质询时仍须尝试匿名获取令牌。匿名可读、认证服务故障、未知可见性、标记损坏或缺失都会阻止上传。初始化成功后，发布方仍会重新检查。

初始化未通过可见性检查时，按错误中的目标包名和实际状态排查。确认目标可用后，重新运行 `nixcache init` 或对应的初始化工作流。

- `public` 表示公开。立即停止写入，核对目标并评估已有内容的公开范围。[GitHub 公开包无法改回私有](https://docs.github.com/en/packages/learn-github-packages/configuring-a-packages-access-control-and-visibility)。另选独立的私有目标后再初始化。
- `internal` 表示企业内部可见。请管理员在 Package settings 将目标设为 Private 并确认 Actions 访问权限。
- 无法确认可见性时，检查仓库名、令牌的包读取权限和 Actions 访问权限。GitHub 的 404 可能来自目标不存在或访问受限。若刚创建包，等服务同步后再重试。

## 从路径清单重建索引

适用于保存受控路径清单的私有包。索引格式不兼容和可变元数据意外丢失都走同一入口。保留 `nixcache-initialized`、受控路径清单和正文。无需预删旧生产入口，勿用 `init` 重置。

在与构建、发布、修复和回收互斥的 Linux 写作业运行 `nixcache rebuild-index`。传入 `--repo owner/repo --public-key "$trusted_key" --github-token-file "$token_file"`，授予 `packages: write`。不读取签名私钥、旧账本、快照、私有配置或构建材料。不需安装 Nix 或构建系统。

1. 核准私有包、初始化标记和匿名拒绝后，工具把 `nixcache-scheduling` 标签切到独立空标记表示暂停。调度方在检出构建输入前先用只读命令 `nixcache check-scheduling --repo owner/repo --github-token-file "$token_file"` 复核。写命令也会核对，个人代理仍可读可用快照。
2. 按版本枚举，含无标签版本、旧目标以及取消前完成的上传。核验清单归属、Nix 签名、压缩绑定和唯一归档层。每个压缩摘要只查一次存在性和大小。仅缺少私有记录的引用才按路径哈希向官方缓存请求签名证明，递归核实完整路径，支持自引用和环。
3. 去掉无效副本后，按压缩大小、正文摘要和清单摘要升序选择。内容冲突、坏清单、坏正文和缺少依赖会隔离相应的私有路径及依赖方。清单无法证明原始平台和发布时间，重建后来源平台留空。失去清单和标签的版本已经没有路径身份可恢复。
4. 提交前再次核对全部版本 ID、摘要及标签。分页中断、版本变化、权限或网络故障均会中止。只切换一次 `cache-index`，正文和未选中的压缩副本也从恢复提交起受[产物保留期](#查询与回收)保护。响应丢失只回查冻结摘要。
5. 回读新生产索引、账本和每个分片，对一个无引用的 `nixcache-probe` 实际下载并核对两种签名、压缩摘要及解压内容。通过后才恢复调度。其他归档的等长正文损坏只能在后续下载校验时发现。

成功时标准输出为 JSON。查看 `invalidManifests`、`invalidArchives`、`conflicts`、`unresolved` 和 `isolated`，判断仍有多少无效清单、故障副本、冲突、缺失引用和被阻断的路径。各项可能重叠。重建中断后只要暂停标记已经写入，构建、发布、修复和回收会保持暂停。排除故障后重新运行同一工作流，不能手动挪动标签绕过探针。若最初就无法取得权限或写入暂停标记，须先在调度方保持停写。

## 捕获构建结果

在受信 CI 中[登记目标并启动本轮代理](#登记-ci-构建通知)。构建返回后、停止代理前，将 `nix build --keep-going --json` 输出文件交给 `actions/capture` 的 `build-json` 输入，另传 `system`、`input-id-file` 和 `artifact-key`。失败且输出为空时，调用方可按已登记目标把 `{"failedBuild":["/nix/store/…-target.drv"]}` 写入文件。工具按原目标查找已实现的输出及构建依赖，不扫描全局 Store。成功根产物仍须验收运行时闭包。

原生入口为 `nixcache capture --repo owner/repo --system "$system" --run-id "$run_id" --run-attempt "$attempt" --input-id-file "$input_file" --build-session "$session" --build-json build.json --output-receipt receipt.json`。代理排空通知并补齐遗漏，独立生成验收探针。只有失败构建没有已实现路径、本轮未发生读取故障且收尾能复核生产索引时才允许空捕获。归档读取被拒绝或内容校验失败后，后续查询成功也不能将结果改为空捕获。不要提前清理派生或已实现的输出。每轮用新文件保存回执，仅可上传认证加密后的附件。

捕获 Action 使用 `--delivery-directory`、`--github-output`、`--summary` 和独立的附件密钥文件。工具先交付回执密文，再写入捕获状态。传入 `--observe` 时，工具根据同一会话的构建前基线、复制事件和上传记录生成 `sample-<平台>.enc`，用回执原始字节的摘要绑定样本。样本写入失败保留已交付回执，发布后按缺失样本处理。

收尾核实登记范围时，派生图内未列出路径的选定输出由本机 Nix 离线分批预演。每批最多 512 个选择器。参数按字节计，含分隔符和结尾空字符，合计不超过 64 KiB。至多同时运行两批，当前两批全部核对通过才继续。每个派生及输出名分别匹配，遗漏、重复、多余或无效的结果都会阻止签发回执。仅接受本轮已实现的路径，不从构建报告扩充授权。

若 `nix-store --query --requisites --include-outputs` 因引用环等原因失败，代理用 `nix-store --check-validity --print-invalid` 分批核实登记图中的路径。收尾时一并检查按派生和输出名精确预演得到的路径。有效性检查本身不会授予未选定输出签名或上传权限。

同一派生的选定输出可能在运行时依赖它的其他输出。代理在构建前沿已登记目标的输入边读取本机 Nix v4 派生图，仅记录有选定输出的派生所声明的其他静态输出。收尾只承认从同一派生已选且已实现的输出出发，沿 Store 实际引用走过至少一条边后到达的已实现路径。路径须与登记时记录的完整路径一致。例如仅选择 `out` 时，若 `out` 经 `bin` 引用 `lib`，两个依赖都可核实归属。未被引用的 `dev` 即使已实现也不会因此纳入捕获集合。未选定且路径未知的输出不预演。候选不增加根产物、不触发构建或预取，也不改变后台签名及上传范围。

失败目标的选定根尚未实现时，代理在 `partial.outputs` 中保留已核实的预期路径作为失败证据。即使所有根都未实现，只要选定的构建依赖已实现并通过核验，仍可取得部分回执。此时 `roots` 和 `runtime` 均为空，捕获集合只含已实现的依赖及独立探针。

收尾遍历闭包时，代理用 `nix path-info --offline` 分批读取本机 Store。遇到引用环等导致批量查询失败的情况，只拆分失败的批次，保留已核实的查询结果。单条查询仍失败、返回路径与请求不符或本机元数据缺失时，代理拒发回执。

`actions/capture` 的 `result` 输出为 `complete`、`partial` 或 `empty`。前两者必须成功保存完整回执。仅当构建失败、图中没有已实现的路径且生产视图通过复核时返回 `empty`。授权、上传或校验失败时保留失败结论。

## 官方缓存查询

构建代理在后台上传和收尾补漏时核实官方证据。生产索引命中的私有路径先核对内容和签名，复用后写入回执，等待整轮提交。其余路径按以下规则处理。

- 已有官方签名时，使用 [Nix 默认的官方公钥](https://nix.dev/manual/nix/stable/command-ref/conf-file.html#conf-trusted-public-keys) 在本地验签。验签通过即可免上传。只有签名名称相同无法通过验证。
- 对登记时已选的输出和源码，仅有第三方签名时可以查询官方缓存。无签名、含本仓库签名或已有官方签名的已选路径，以及探针和 `.drv` 文件均不触发这类查询。
- 受信 CI 收尾时重新核实生产索引，并从登记图中已实现的路径沿本机实际引用遍历闭包。同派生的其他已核实输出和图外运行依赖先复用当前私有条目、当前账本的官方证明或本机有效官方签名。若仍缺证明且未被隔离、没有冲突，可按哈希向官方补查，包括无签名或仅有第三方签名的依赖。后台通知、未登记目标和构建报告不能单独触发这类查询。
- 查询只向 `https://cache.nixos.org/<路径哈希>.narinfo` 发起匿名 GET。仅发送路径哈希，不携带凭据，不跟随重定向，不下载或探测 NAR。收尾补查使用独立直连客户端，沿用收尾补漏的并发限制。
- 只有当官方 Ed25519 签名有效，且完整路径、NAR 散列、未压缩大小和引用集合与本地一致时才跳过上传。压缩方式可以不同。同一哈希的官方签名有效但完整路径或内容不同，代理拒绝签发平台回执。超时、签名无效、元数据格式错误或响应超过 1 MiB 时，仅对原来已选的输出和源码保留私有上传流程。
- [同派生的其他已核实输出](adr/0006-verify-official-substitutes.md#收尾核实同一派生的其他输出)只有在补查明确返回 HTTP 404 时才能转入私有签名和上传。私有条目隔离或内容冲突直接拒绝。缺少可复用证明时，若本机有同名官方签名却无法通过验签，同派生候选直接拒发回执，图外依赖仍可向官方补查。补查取得的签名无效时，两类路径均拒发回执。
- 每次网络查询最多 5 秒。当前没有关闭此查询的参数或环境变量。使用上传会话前须确认允许向官方服务发送这些候选路径的哈希。

图外路径一律禁止私有签名或上传。图外依赖缺证、补查失败、内容冲突或私有条目隔离时，代理拒发整个平台的回执，仍为不受影响的独立路径补漏。补查不会解除隔离。

若官方路径仅因其依赖故障而间接隔离，收尾仍可核对账本中的官方证明。代理仍禁止读取或回源，捕获须核实完整依赖闭包，统一发布时仍处于隔离状态的路径不能发布或续期。

收尾先在完整的本机引用图上核实同派生归属，再排除后台拒绝项、复用冲突项及其引用方。受阻引用方的独立依赖仍可补漏。调度时优先核对仍有最长引用链在等待的已就绪项。互相引用的路径按同一组调度，整组完成后才解锁外部引用方。

官方可替代路径仍在捕获集合中，在回执中标记为 `official`，不计入新增上传或私有缓存续期。回执保留官方签名，发布和验收会离线复核。查询只确认官方签名的元数据，读取方仍需能从官方缓存取得对应归档。完整验收会实际下载运行时闭包。详见 [ADR-0006](adr/0006-verify-official-substitutes.md)。

## 本机运行日志

手动运行命令时，在子命令后加一次 `--log-level`。例如，下面的前台代理在标准错误显示启停、监听端口和逐份归档的下载信息。仓库、公钥和系统凭据库的准备见[个人设备](#个人设备)。

```fish
nixcache proxy --personal --repo owner/repo --public-key "$trusted_key" --github-token-stored --segments memory --log-level debug
```

默认值为 `off`。`info` 显示运行概况，`debug` 增加逐项操作，`trace` 同样省略请求细节。`warn` 和 `error` 只放行相应级别及更严重的运行日志。命令结果、进度、告警和故障诊断不受级别影响。重定向标准错误时日志不带颜色，但其中仍可能含有本机故障详情，请勿公开。

日志级别只对本次命令生效，不读取 `RUST_LOG`，不改变常驻代理或 `exec-temporary` 启动的代理。GitHub Actions 校验参数后关闭运行日志。需要保存故障详情时使用[私有诊断文件](#加密附件)。

## 加密附件

标准输出保留命令结果。进度和告警写入标准错误，不会混入 JSON 或路径清单。本地失败会在标准错误中逐项列出原因和传播位置。指定全局参数 `--diagnostic-output <新文件>` 可以单独保存私有诊断。工具首次记录故障时以仅允许本人读写的权限创建文件，不覆盖已有文件。该文件可能包含私有路径和外部输出，应在加密后清理。公开工作流禁止上传明文。

需要由命令直接交付加密诊断时，传入 `--sealed-diagnostic-output <新文件>`、`--diagnostic-key-file <密钥来源>` 和对应的 `--diagnostic-repo <缓存目标>`，并显式传入运行仓库、运行编号和尝试编号。该方式与 `--diagnostic-output` 互斥。命令在独立临时目录收集故障，只在成功密封后交付密文。密封失败时保留原退出状态并告警。

正常未命中和无故障的成功操作不产生附带诊断。发生重试或因残片读写失败改用内存交付时，具备附件密钥的步骤即使最终成功也会交付七天的加密诊断，关闭构建观测仍然有效。加密或上传该诊断失败只产生固定告警，原任务保留自己的退出结果。验收使用的 `--diagnostics` 独立保存结构化证据。只有验收失败并明确发现缺失或冲突时，才将证据和原快照另行保留两天供复核。

附件密钥是 32 字节随机数据的标准 Base64 编码。选用已有工作流时，使用与运行仓库的 `NIXCACHE_ARTIFACT_KEY` 相同的密钥。首次配置新仓库时，在受保护的目录生成独立密钥文件，确认仓库没有同名 Secret 后，再通过标准输入交给 GitHub。不要为已有附件重新生成密钥。保管好原文件，新密钥无法解密旧附件。

```fish
# 仅用于首次创建，独占创建文件，避免覆盖已有密钥
python3 -c 'import base64, os, secrets, sys; os.umask(0o077); open(sys.argv[1], "xb").write(base64.b64encode(secrets.token_bytes(32)))' "$artifact_file"
and nixcache artifact check-key --artifact-key-file "$artifact_file"
# 单独确认同名 Secret 不存在后再执行
gh secret set NIXCACHE_ARTIFACT_KEY --repo owner/ci < "$artifact_file"
```

在 SSH、桌面或本机 AI 环境中，解密只接受显式提供的文件路径或文件描述符路径。命令不读取系统凭据库，不询问密码，不从环境变量补值。密钥文件缺失、内容无效或附件认证失败时不输出相应文件的明文。

```fish
nixcache artifact decrypt receipt.enc --output receipt.json --artifact-key-file "$artifact_file"
nixcache artifact decrypt --input-dir ./artifacts --output-dir ./private/decrypted --artifact-key-file "$artifact_file"
```

目录模式只处理普通 `.enc` 文件，不跟随符号链接。请提供互不包含的真实目录路径。保留子目录并只去掉最后一个后缀，`build/metrics.enc` 和 `publish/metrics.enc` 分别输出到 `build/metrics` 和 `publish/metrics`。单文件省略 `--output` 时原样写入标准输出，批量模式只写文件。新建目录权限为 `0700`，文件为 `0600`。空目录直接报错，不读密钥。批量只在进程内复用密钥，逐份验证。已有目标不覆盖，损坏或写入失败时保留其他成功结果，最终返回非零。修复后仅重试失败文件，或改用新的空输出目录。分析结束后自行清理明文，勿提交或上传。

成功时平台观测另列本机登记范围核实耗时 `scopeMs` 和闭包查询耗时 `closureMs`，缺少观测时标为未知。两项均已包含在从 Nix 退出至本机签发回执的 `finishMs` 中。

开启观测时，加密平台样本 `sample-<平台>.enc` 的 `officialLookups` 列出收尾实际向官方补查成功的依赖路径哈希。若有同派生输出在官方返回 404 后成功暂存，`siblingCandidates` 列出这些路径的哈希。该字段包括复用已有正文但另建路径清单的候选，实际上传以回执的 `outcomes` 为准。先核对样本的 `receipt` 与同轮同平台回执明文的 SHA-256，再按哈希在回执的 `capture.paths` 查完整路径和签名。未生成样本或缺少该字段时，不能推断查询次数。

构建代理收尾失败时，捕获 Action 将受保护的会话文件 `capture-failure.json` 作为 `captureFailure` 追加到加密诊断。排查时先看 `stage` 和 `errors`，再看排空、范围核对和闭包查询耗时。只有加密附件可以上传，禁止公开会话文件、解密内容或路径样本。

- `errors` 按首次观察顺序列出后台和补漏的失败尝试。按阶段、操作、尝试次序、处理方式及错误类别统计 `count`。每组的 `chain` 记录错误类型链。`observations` 按发生顺序逐项列出路径、预期值和实测值，无法取得的字段为 `null`。`sample` 方便定位首项。分组还可带有 HTTP 状态、进程退出码和 I/O 类别。错误说明仅取已知本地检查、标准 HTTP 短语、Zstandard 的固定解码错误及与查询路径一致的固定 Nix 报错，排除原始地址、凭据、任意响应和其他进程输出。仅知道阶段时，错误列表可为空。
- 对 `stage=evidence` 和 `stage=reuse`，逐组查看 `paths` 中全部已核实路径。收尾补查的 `chain` 区分 HTTP 状态（见 `httpStatus`）、超时、传输中断、正文过大、元数据无效、路径哈希不符和签名无效。有效证明与本机内容不符记作 `officialConflict`，隔离私有项记作 `isolated`。同轮补查成功的依赖全名保存在 `captureFailure.officialLookups`。已经暂存的同派生新增候选全名保存在 `captureFailure.siblingCandidates`。因依赖受阻而未执行的检查不计为查询。
- `phase` 区分 `background` 和 `reconcile`。`attempt` 为同一路径跨阶段的导出次数，从 1 开始，0 表示不消耗导出机会的检查。`decision` 区分重试 `retry`、留待补漏 `defer`、次数用尽 `exhausted`、永久拒绝 `reject` 和检查失败 `failed`。先前的临时错误可能已恢复。
- GHCR 读取在同一次导出内重试时，`operation` 标明读取操作，`readAttempt` 为该次读取从 1 开始的尝试序号，`retryMs` 为下一次读取前计划等待的毫秒数。这些重试不增加 `attempt`。检查空捕获被拒时，留意 `indexRefresh`、`archiveRead` 和 `readHealth` 中的索引、归档及整轮读取故障。
- `stage=queue` 和 `decision=defer` 表示后台排队时已满，留给收尾处理。此时 `operation` 标明复用与官方证明队列 `proof`、大归档队列 `large` 或小归档队列 `small`，`attempt` 为 0。
- `stage=pathManifest` 表示核实受控清单时失败。`detail` 可区分缺少 narinfo、独立绑定签名或归档层等本地检查失败原因，不含远端清单原文。
- `stage=rejected` 表示后台永久拒绝了 `rejected` 条路径。`followup` 记录后续停在哪一步，`complete` 只说明独立分支补齐。收尾排除后台拒绝的路径、复用时才发现的同路径冲突及所有引用方，共计 `blocked` 条。闭包尚未查全时该值为 `null`。即使独立分支补齐，该平台仍不能提交回执。`stop` 会沿用同一拒绝结果。
- `selected` 和 `outside` 统计参加补漏的路径数和其中图外的路径数。已核实归属的同派生输出不计入图外。补漏中直接失败的路径计入 `failed`，其中图外路径计入 `unproven`。隔离而未补查、补查后发现内容冲突的图外路径也在此列。不能据此推断补查次数或 HTTP 404 数量。逐项原因见 `errors[].chain` 和同组的 `paths`。未补齐的路径及受影响的引用方计入 `missing`。补漏前便停止时，这些计数为零也不能证明整个捕获集合已核实。

调度恢复由调用方在 `ci capacity` 的计划和执行步骤同时指定 `--retry-unassigned-macos`。前两次失败可恢复所有确认没有分配到机器的平台。此后只有启用该选项且两条容量注解和作业状态仍然吻合时，才按未分配的 macOS 作业编号持续重试。构建已经开始、主动取消或存在其他失败时停止。

对涉及私有材料的 Action 传入 `artifact-key: ${{ secrets.NIXCACHE_ARTIFACT_KEY }}`。构建输入、平台回执、发布计划、未提交凭据和发布记录均加密保留两天，GC 明细和失败诊断加密保留七天，公开上传汇总、加密存储盘点和加密观测记录保留 30 天。用 `nixcache artifact seal inputs` 与 `nixcache artifact open inputs` 传递构建输入，标识仅保存在 Runner 本地文件中。构建及统一发布的请求体身份和消费时间只进入加密计量日志。远端操作明细留在 Runner 的私有文件中。原生工具通过 `--artifact-key-file` 读取附件密钥。该文件与 GitHub 令牌文件分开管理。

## 发布与验收

1. 各平台[登记目标](#登记-ci-构建通知)后启用构建期间后台上传。构建返回后[捕获结果](#捕获构建结果)，再在 `if: always()` 步骤里用 `actions/proxy` 的 `operation: stop` 清理代理。
2. 由一个与回收及恢复互斥的任务调用 `actions/finish`。传入实际构建轮次 `round`、全部预期平台 `systems`、输入来源尝试 `input-attempt`、发布任务名 `publish-job`、验收级别 `level`、快照复验期限 `snapshot-ttl-hours` 和 `receipt-attempts`，例如 `{"x86_64-linux":2,"aarch64-darwin":1}`。重跑平台即使没有生成新回执也会改变构建轮次。只有本次构建工作流核实过的回执尝试才能参加发布。
3. 发布任务需要 `packages: write` 和 `actions: read`，配置 `repo`、`artifact-key` 与独立的 `public-key`。发布端核验包私有性、拒绝匿名读取、回执来源、输入、签名及闭包。无需签名私钥。集合为空时停止。同一路径的原始内容或引用冲突时整轮停止。仅压缩版本不同时优先沿用当前有效版本。
4. 在独立的只读验收任务安装 Nix 和匹配版本的工具，将发布步骤的 `round`、`attempts` 分别传给 `actions/verify` 的 `round` 和 `receipt-attempts`。

缺回执和上传失败的平台不参与发布。构建失败但回执完整的平台仍可发布已实现的依赖和成功根。部分发布会保留失败结论，不能抵扣全平台完整验收。没有成功根的平台仍须恢复独立探针。

读取 GHCR 元数据或用 HEAD 核对归档大小时，连接中断、超时和 HTTP 502、503、504、522、524 会按 250 毫秒和 500 毫秒的间隔最多重试两次。重试只针对失败的读取。权限、归档缺失和大小冲突仍按原规则处理。使用独立请求预算的盘点不会叠加重试。

### 登记 CI 构建通知

用 `nixcache ci source plan --attribute packages --target-depth 1 --output counts.json` 按系统平台发现目标数量。登记时向 `nixcache ci source register` 传入相同的 `--attribute` 和 `--target-depth`，另传仓库、平台、输出目录及已核实的本轮输入。`--target-depth` 是平台下到目标的属性名个数。单层包集合取 1，按类别分组的包集合取 2。属性名内的点保留在当前层。工具只枚举属性名，登记时才求值所选平台的派生。省略 `--timing` 时不读时钟，计时或写入计时文件失败只告警。

`nixcache ci source prewarm` 在当前工作目录更新一次临时锁文件，并按可达输入路径比较更新前后的锁定来源。只公开新增、更新及移除数，忽略节点编号和重复的 follows 引用。输入更新失败会停止操作。比较失败单独告警，详情可通过 `--sealed-diagnostic-output` 交付，后续仍须核实锁和输入标识。

在受信任的 Linux 或 macOS 构建作业中，用 `nix build --dry-run --offline --json --no-link` 预演本平台配置。把返回数组放入 JSON 清单的 `targets` 字段，保留每项的 `drvPath`、输出名和路径。其余字段均为字符串。

| 字段 | 依据 |
| --- | --- |
| `repo`、`system` | 缓存仓库 `owner/repo` 和本平台的 `--system` |
| `runId`、`runAttempt` | 本次作业的 `GITHUB_RUN_ID` 和 `GITHUB_RUN_ATTEMPT` |
| `inputId` | 从已验证的加密输入恢复的提交及锁文件标识 |

`actions/proxy` 通过 `nixcache proxy-session` 核实本轮端口、目标清单、就绪标记和构建钩子。后台代理绑定回环端口并核实快照后才登记就绪。只读会话还需刷新全局索引。停止时核对已排空记录，尚未排空的构建先等待通知处理完成，再请求本轮代理关闭。排空或退出异常会写入私有诊断，命令模式保留受托命令的原始非零状态和信号。

仅在 Runner 私有目录保存清单。启动 `actions/proxy` 时同时传入 `system`、`build-targets`、`receipt-ttl-hours` 和 `input-id-file`。原生代理除目标、运行信息和签名参数外，还需 `--system`、`--build-targets`、`--build-session`、`--receipt-ttl-hours` 和 `--input-id-file`。工作流通过代理 Action 的 `build-targets-sha256-file` 传入独立保存的清单摘要文件路径，内容为清单原始字节的 SHA-256 小写十六进制字符串，不带换行。设置后摘要缺失或不匹配都会拒绝启动。代理使用 `nix derivation show --recursive` 的版本 4 派生图追溯输入边，只接受本轮选定的输出和可证实的依赖。登记失败时不启动构建。

先用 `actions/proxy` 的 `operation: preload` 启动代理并传入签名材料，代理从 GHCR 加载生产索引并等待登记。与此同时独立求值，先写摘要，再原子交付目标清单。调用 `operation: ready` 等待派生图和索引验签全部通过。代理再次读取 `cache-index`，变化时重载并确认最新摘要，才固定本平台的覆盖率基线。代理只在 `$RUNNER_TEMP/nixcache-metadata` 中复用已核实的不可变层，每次刷新仍从 GHCR 读取可变入口。正式构建直接使用登记的派生和输出选择器。只有代理接收包令牌和签名私钥。

为 `preload` 和 `ready` 分别传入 `repo`、`system` 和 `artifact-key`，单步启动时则传给 `start`。代理在构建前退出或等待就绪超时时，查看 `nixcache-proxy-diagnostic-<平台>-<操作>-attempt-<尝试号>`，按[加密附件](#加密附件)中的命令解密 `proxy-diagnostic.enc`。附件保留七天，包含失败阶段和能够取得的代理错误链、进程输出。进程被强制终止时可能没有错误文本。只有失败后的加密步骤接收附件密钥，诊断交付失败不改变原操作的失败结果。正常就绪后的诊断随捕获阶段交付。

代理空闲时分批核对本机已实现的登记路径，优先处理新通知。大小归档使用独立传输槽。队列已满时将溢出路径留到收尾补漏，不阻塞其他队列。每条路径的上传首次立即执行，临时故障时分别等待 2 秒和 4 秒再试，后台与收尾合计最多三次。后台保留最后一次给收尾，权限或校验错误直接拒绝。相同正文可复用，每条新路径仍须有自己的清单和两份签名。导出器在内存中签名，保留本机 Store 的原始签名。

代理 Action 的 `start` 或 `ready` 步骤通过 `build-session` 输出私有会话目录。将该输出传给构建脚本和捕获 Action 的同名输入。读取其中 `hook` 文件的内容作为本次构建的 `--option post-build-hook` 参数。按 [Nix 钩子规则](https://nix.dev/manual/nix/stable/command-ref/conf-file.html#conf-post-build-hook)，调用用户必须受信任，daemon 可用 root 身份运行该入口。只在隔离的 Runner 上启用，保护临时目录和程序文件，禁止让不受信任的代码改写。钩子只发送非阻塞的本机数据报。不要给构建命令传递签名私钥。

代理对照 Store 中的实际派生、路径和 NAR 元数据，按路径去重。会话内的 `authorized.jsonl` 保存已核准的路径和首次观察时间，仅用于本机核对，禁止公开上传或作为以后构建的授权。收尾重新遍历登记目标和真实闭包，按完整指纹复核内存候选，补齐原有输出、下载路径及丢失的通知。已核实的候选只进入平台回执，直到汇总提交才对读者可见。HTTP 读取入口不接收构建通知，个人代理不能开启本模式。

同一代理会话内，后台上传和收尾补漏共享[已核实的压缩结果](adr/0034-reuse-verified-results-during-capture.md)。相同原始 NAR、大小和压缩设置正常只压缩一次。每条新路径仍要核实本机导出、回读远端完整正文、单独签名并回读清单。正文明确缺失时可补传，摘要或大小不符时停止。重启代理后重新取证。

### 交付故障诊断

`nixcache build` 按已登记清单执行 Nix，独立记录 Nix 退出、事件流完整性和报告写入结果。`--result-file` 只追加允许公开的状态。Nix 构建失败时，`failure-ready=true` 表示失败目标和加密诊断均已生成。工作流还须确认必需诊断已上传，才允许捕获该平台的部分产物。该平台无法交付时，其他合格平台仍可发布，整轮保留失败结论。

`download-inputs` 按 `--input-attempt` 核对原运行输入密文，交付输入标识及可选的加密锁文件。`publication-inputs` 在下载前核对完整附件列表和历史发布尝试。缺少一份回执只影响对应平台。已列出的回执下载失败时停止，不能改判为该平台没有回执。`snapshot download` 和 `snapshot restore` 分别保留下载与解密错误。`artifact gather` 独立密封附带诊断，捕获后代理仍可继续写入。停止代理时传入仓库、平台和附件密钥以补交尚未确认上传成功的故障。捕获阶段加密后只记录候选位置，附件上传成功后才确认交付。附带诊断失败只告警。

### 选择验收级别

首次冻结时由工作流传入 `level`，选择 `full` 或 `incremental`。工作流自行识别新包和日常回收后的空索引。只读重试沿用原级别，不重新查询历史。回执签发和快照冻结分别按 `receipt-ttl-hours` 和 `snapshot-ttl-hours` 计算到期时刻，两者均为正整数。快照的复验期限还受各份所用回执的到期时刻限制。

两级验收按冻结清单的摘要加载原生产快照，逐条核对捕获集合的身份、签名、引用和来源尝试。原快照缺失、验签失败或捕获路径在原快照中直接或间接隔离时立即停止。重试只在原快照的有效期内有效，期间即使已发布更新也沿用原摘要。

增量验收仅检查各平台探针和本轮变化的实物。新增路径即使复用已有压缩正文也要检查，直接修复、重压缩、清单变化同样计入。纯续期和仅因依赖恢复而解除隔离的路径免查实物。完整验收检查本轮全部私有路径。两级均对所选范围逐路径回读受控清单并验签，按压缩摘要去重核实正文存在性及大小。多条路径可以共用正文，但不能用一份清单代替另一份。

每个平台的独立探针都从空文件缓存恢复。探针正文为 UTF-8 两行，首行为 `<system> <run>.<attempt>`，次行为本次捕获独立生成的 32 字节随机值，以 64 个小写十六进制字符表示。两行均以 LF 结束。随机源失败时停止捕获。首次切换时用实际下载的两个探针核验读取结果，禁止将正文或随机值写入日志、回执或附件。

增量验收将本轮变化与所有参与平台运行时闭包按压缩摘要取交集。即使变化路径仅为构建依赖，只要另一条运行时路径使用同一正文，也要下载并验证一次。完整验收还从空缓存恢复每个平台所有成功根产物的运行时闭包，核对内容、引用和签名。仅冻结时已确认官方签名的外部路径可使用原官方归档。两级均不批量下载纯构建依赖。

各平台分别记录 Nix 退出至加密回执附件交付的时长。统一发布以调用方在首次汇总平台作业前写入 `$RUNNER_TEMP/publication-start.json` 的 `attempt` 和 `startedAtMs` 为起点，以冻结计划、提交及回读核实后为终点，包含中间等待。验收另列级别、原快照、归档检查、实际下载、探针和恢复计量。无有效数据时保留未知。

公开摘要分别报告各平台私有路径合计、去重后归档数、正文和清单检查数、实际下载量。检查数按逻辑对象统计，重试不增加检查数。归档检查失败时，摘要按缺失、鉴权失败、超时、服务故障和内容冲突分别计数，同一份归档的正文和清单可以各有一处故障。加密诊断记录目标仓库、运行和原构建尝试、快照摘要、首次冻结时间、验收级别，以及各故障路径的哈希、压缩大小、受控清单摘要和两项检查结果。验收不会写回缺失内容。采取修复操作前需要再次核对当前元数据与归档。

同一份共享正文的故障只按压缩摘要计一次，即使多条路径同时受影响。清单故障按路径分别计数，修复所用密文仍包含全部受影响路径。

### 冻结和重试

密文中的 `round.receipts` 以平台为键，每项同时保存来源尝试 `attempt`、回执原文 `body` 和摘要 `digest`。验收和观测按同一项核对，公开输出只含各平台的来源尝试。

发布任务先通过 `nixcache publication prepare` 生成加密计划，绑定生产基线、原始生产清单与摘要、全部有效回执及其来源和摘要、选定的路径与归档、清单、变化集合、首次冻结时间和验收级别。完整验收还固定运行时闭包所需的官方归档。计划上传成功后，`publication commit` 复查基线并一次切换 `cache-index`，回读成功后才交付另行认证的加密发布记录 `snapshot.enc`。

仅重跑发布时优先使用同轮的发布记录。只有计划时，`publication recover` 按原摘要只读回查原清单字节及实际条目。两件均缺失时，从构建轮次起逐次核实发布作业未进入提交，历史不全或状态不明均须停止。重跑构建将开启新轮次，原回执限同运行同输入、未重新执行的平台，达到签发时记录的期限即失效。沿用前逐路径复查受控清单，按压缩摘要复查正文大小。

新计划须含至少一份本轮核验通过的回执。重跑平台均未交付有效新回执时，保留原快照和失败结论，禁止单独用旧回执再次续期。旧回执中的路径若仍受隔离影响，排除该平台并保留失败结论，其他有效平台可提交。若本轮有受信补传，则按补传后的引用图复核可读性。同一路径的原始内容或引用冲突始终阻止整轮提交。

独立复验使用原构建轮次下载 `nixcache-snapshot-attempt-<轮次>`。达到快照到期时刻、附件不可恢复或原归档丢失时重新构建。补写记录不重置时间，不改变保留期限。

### 独立复核缺失或损坏的归档

同一份诊断中独立的故障分开复核。部分归档状态不明时，仍提交其他确证的隔离，保留不明项原状态，按路径报告 `uncertain` 并返回失败。原始材料或生产索引无法核实时停止整批操作。

加密计划中的 `round.rejected` 按平台记录被排除的回执。跨尝试复用会分别复查各清单与去重后的正文，保留每项失败和可用的大小信息。公开统计只标记本轮是否有平台被排除。

失败的验收诊断 `verify-diagnostic.enc` 保留七天。解密后的 `kind` 为 `failure` 时，`category` 和 `causes` 说明失败类别和错误链，不能用于修复。`kind` 为 `archives` 时，`evidence.faults` 按路径哈希列出预期清单与大小、正文及清单各自的核对结果，以及可取得的实测大小和原因。外部程序的原始日志可能包含私有输入，允许原样加密保存，解密后不要公开。

缺失或内容冲突任一计数大于零时，`actions/verify` 将原始密文 `snapshot.enc` 与 `verify-diagnostic.enc` 作为 `nixcache-repair-attempt-<验收尝试>` 保留两天。只有鉴权失败、限流、超时或服务异常时不交付修复材料。原运行的失败、发布和续期结果保留。

独立修复作业与发布、恢复、回收共用互斥组。它只用受信默认分支的调度代码、固定发行版、签名公钥和附件密钥，权限为 `contents: read`、`actions: read` 和 `packages: write`。核对仓库、工作流文件、分支、原运行、尝试和附件归属后，从事件传入来源信息，保留本次修复作业自身的运行标识。

```fish
set -l repair --repo owner/repo --public-key "$trusted_key" --github-token-file "$token_file"
set -a repair --artifact-key-file "$artifact_file" --run-repository owner/ci
set -a repair --run-id "$GITHUB_RUN_ID" --run-attempt "$GITHUB_RUN_ATTEMPT"
nixcache snapshot repair $repair --input snapshot.enc --diagnostics verify-diagnostic.enc --source-run "$SOURCE_RUN" --source-attempt "$SOURCE_ATTEMPT"
```

工具复核原冻结快照与当前生产条目，按路径清单和正文分别取证。身份已变的项跳过。权限、限流、超时和服务异常不作为缺失依据。确证单个清单丢失或损坏时隔离该路径，正文缺失或损坏影响共用它的所有路径。隔离沿私有与官方引用反向传播，覆盖环和多层依赖。其他产物照常读取。隔离和领取只修改生产账本，保留原有续期时间。

清单缺失时，先提交隔离，再实际下载正文，核实压缩与原始 NAR 的摘要和大小。工具用已有签名还原原清单，核对摘要，以 `If-None-Match: *` 提交并回读。已有清单与原件不一致时停止。补建不需要私钥，不重传 NAR。所有写入者均须共用互斥组，不能假设注册表支持条件写入。公开摘要中的 `restored` 表示实际补建并回读通过的清单数。

### 构建时自动补传

正文缺失时等待后续受信构建。仅本轮授权范围内的路径允许重新导出和上传。原始内容与引用必须匹配现行签名，压缩身份变化时保留原快照所指向的版本供独立复验。切换前重新核对解除隔离的所有路径的签名、清单、引用和正文。仍依赖其他故障的路径继续隐藏。直接修复或恢复的路径在下次参与发布时计入变化，仅因依赖恢复的路径不计入。

手动运行 `nixcache snapshot repair-recovered` 可在恢复后复查隔离的归档和清单。该命令不依赖原运行材料，不调度复验。

### 修复后自动复验

原失败作业完成后或后续构建结束时，修复作业使用 `nixcache snapshot retries` 查询未领取的候选，逐项核对原失败运行、尝试、验收作业、故障附件和原构建轮次的快照密文。在共用同一互斥组的写作业中执行以下命令。

```fish
nixcache snapshot repair $repair --claim-retry --input snapshot.enc --diagnostics verify-diagnostic.enc --source-run "$SOURCE_RUN" --source-attempt "$SOURCE_ATTEMPT"
```

全部原故障已复核通过且原快照尚未领取时，工具将一次领取记入生产账本并返回 `retry` 为真。无候选或重复领取均不写入。批量领取时，调用方先将候选与所选作业编号配对，每项包含 `snapshot` 和 `job`。`snapshot claim-retries --candidates 文件 --result-file 输出文件` 核实原件和期限，只交付成功领取的计划。调度作业调用 `rerun-jobs --plans-file 文件`。查询失败明确报告请求未发出，派发失去响应报告结果未知，两者都返回非零。释放互斥组后，独立调度作业仅以 `contents: read` 和 `actions: write` 重跑原验收。调度中断、结果不明或再次失败均不自动重发。验收只读原快照，沿用级别、回执来源和首次冻结时刻。达到最早到期时刻、材料丢失或归档身份变化时须重新构建。

### 生产索引读取

代理启动时读取 GHCR 生产清单及其索引、分片和账本，核对签名、引用与隔离状态，保留构建前覆盖率基线。刷新成功后整体替换当前视图。读取归档时发现缺失会重新核对生产索引，确认撤下后返回未命中。隔离路径在常规和私有入口均返回 404，禁止回源。权限、服务或完整性错误不会绕过核验。个人代理不提交隔离或修复请求。

## 个人设备

`--baseline-ttl` 指定基线索引刷新间隔，默认 300 秒。代理状态中的 `baseline_ttl` 以秒计，`baseline_entries` 统计基线条目，`index_entries` 统计当前索引中的去重条目。

每台设备使用独立的 GitHub 经典 PAT，仅授予 `read:packages`，账号需能读目标包。核实仓库和公钥后，等到终端出现隐藏输入提示后再粘贴 PAT。工具先确认回显已关闭，去掉输入两端的空白（含全角空格）再校验令牌。终端无法安全输入或按 Ctrl+C 取消时停止，包装器也不会继续询问是否回源。登录、状态查询、启动个人代理与刷新时都核对包的归属、私有可见性、初始化标记、拒绝匿名拉取和生产索引。核实通过后才保存 PAT 或开放代理。刷新失败也会停用固定摘要的视图，私有命中和官方回源均需等整套核验重新通过。PAT 保存在 macOS 钥匙串或 Linux Secret Service。Linux 需安装 `secret-tool`。同一份凭据用于读取 GHCR 的生产索引和归档。

```fish
set -l target --repo owner/repo --public-key "$trusted_key"
nixcache auth login $target
nixcache auth status $target
nixcache proxy --personal $target --github-token-stored --segments disk --partial-dir "$partial_dir" --disk-limit-mib "$limit_mib" --partial-ttl-hours "$ttl_hours"
```

通过 `--public-key` 提供独立核对的私有缓存公钥。官方上游使用 Nix 官方公钥。索引、签名和分段归档校验失败都会停止，不能选择回源。

原生命令为每次受保护的调用分配独立的回环地址前缀 `/_runs/<标识>`，命令和构建前钩子读取同一个状态。其他命令刷新索引不会清除本次故障。退出时释放本次状态。标识不含凭据，访问仍使用本地认证。原生 CI 代理不使用这项机制。

[个人命令](../nix/README.md#在缓存环境中执行命令)由 Rust 直接决定重试、降级和阻断。工具自身失败返回 1，受托命令失败时保留其非零退出码或终止信号。命令成功后不会自动重放。非交互或指定快照时无法核实读取、确认完整性故障或要求接管的常驻服务未就绪，均明确报告后置检查失败。

注销会尝试删除系统凭据、撤销本地会话、清理下载残片。失败时逐项报告，重新运行 `nixcache auth logout --repo owner/repo` 可重试全部操作。

个人代理仅监听 127.0.0.1。让 Nix 的用户配置使用 `http://127.0.0.1:37515` 和 `netrc-file = /用户主目录/.cache/nixcache-proxy/owner/repo/local-37515.netrc`。仓库名小写。通过读取权限和快照检查后，代理才生成 0600 文件，里面只有本地随机口令。指定其他端口时，Nix 的地址和文件名都要改用同一端口。请保留签名检查，不要把私有代理配置给所有用户。切换凭据后服务管理器需重启代理。临时代理交互使用 `proxy --personal --github-token-tty`，脚本使用 `--github-token-stdin` 传入匿名管道。两者都只读取一行 GHCR PAT，去掉首尾空白后仅供本次进程使用。使用同一用户的 netrc 向 `/_refresh` 发 POST 强制访问生产索引，GET `/_status` 读取快照摘要、归档字节计数和连接状态。

macOS 上，状态查询、个人代理、列表和元数据默认静默读取已保存的 GHCR 凭据。需要授权时立即报告失败。主动登录、注销时，系统仍可能要求授权。

远程维护时给 `auth status`、`proxy --personal`、`metadata` 和 `list` 分别加 `--non-interactive`。该选项在有终端时也生效。macOS 先禁止本进程的钥匙串交互并复查状态，再按服务名与账号查找一次，最后恢复原交互状态。不会解锁钥匙串或更改访问控制。Linux 的 `secret-tool` 无法保证不请求桌面授权，静默模式直接停止。显式传入 `--github-token-stdin` 的代理无需访问系统凭据库。

远程部署验收只启动受控的[临时代理](../nix/README.md#在缓存环境中执行命令)，明确指定 `--non-interactive`、固定生产清单摘要和仅私有入口。不要在 SSH 会话下激活、重启或等待接管常驻服务。Linux 常驻服务仍可请求系统授权，手动登录和恢复授权留到本机交互会话进行。

直接使用原生程序时，给 `proxy --personal` 加 `--non-interactive --snapshot-digest "$digest" --upstream "" --port "$port" --ready-file "$ready"`，其中 `$ready` 是本次私有临时目录下尚不存在的文件。只在新进程就绪后通过它的 netrc 核对 `/_status` 中的 `snapshot_digest`，然后用同一端口的 `/private` 入口复制到独立空 Store 并验签。凭据不可用、端口冲突或摘要不符时停止，不沿用常驻服务。外部派发程序需自行禁用交互。

要禁止某次构建从官方缓存替代，将 Nix 的 `substituters` 整项替换为 `http://127.0.0.1:37515/private`。此入口只查询私有索引，缺包时返回 404，不向上游发送路径哈希或下载归档。Nix 仍可本地编译。也可以给代理传 `--upstream ""`，让普通入口也关闭回源。

个人代理必须明确选择 `--segments memory` 或 `--segments disk`。前者只用进程内存，后者需要同时提供绝对路径 `--partial-dir`、共享配额 `--disk-limit-mib` 和闲置保留小时数 `--partial-ttl-hours`。配额和保留小时数都是 1 到 4294967295 的整数。CI 代理仍使用普通传输。

压缩后至少 8 MiB 的归档每段 2 MiB，单文件最多 8 路，每个进程合计 16 路。每段最多重试 5 次。目录模式按整份压缩归档预留配额，在预留时清理过期残片，并优先回收空闲最久的残片。超过上限、存储不可用或相同内容正在下载时改用进程内存。完整归档校验后删除残片。

`nixcache cache clean` 清理该仓库在本机各目录的闲置残片，跳过正在下载的归档。它不清理 Nix store、索引、凭据或远端缓存。`nixcache auth logout` 注销本机凭据、结束代理会话并清理残片。退役设备还应在 GitHub 撤销对应 PAT。两条命令都必须显式传入 `--repo owner/repo`。

## 历史报告

以下示例以 UTC+8 划分自然日，查询期包含今天。运行仓库、缓存目标、工作流和作业映射分别指定。多个工作流可重复传入 `--publication-workflow`。作业名称以 Actions 实际记录为准。

```fish
set -l report --repo owner/ci --target owner/cache --github-token-file "$token_file" --artifact-key-file "$artifact_file" \
    --utc-offset-minutes 480
set -l history --publication-workflow 'build.yml=发布' --observations-directory "$XDG_STATE_HOME/nixcache/observations"
nixcache report overview $report $history --min-complete-days 14 --days 30 --html cache.html
nixcache report uploads $report --days 7 --json
nixcache report reuse $report $history --days 14
nixcache report retention $report $history --min-complete-days 14 --days 30
```

工具将显式指定的令牌交给 `gh`，也可用 `--github-token-stdin` 从管道读取。仅在有密文要读时才打开附件密钥。报告没有本机补档时可省略 `--observations-directory`。命令行、JSON 和离线页面只展示汇总值及核实结果。

CI 在构建前记录本机已有路径，采集 Nix 复制事件，为代理、捕获、发布和验收 Action 设置 `observe: true`。按平台和用途分别统计路径数及未压缩 NAR 大小。独立探针与验收下载不参与复用率，本地已有路径不进实际复用分母。新增路径中来源为 `unknown` 的仍计入分母。未取得基线时缺失值不填零。沿用先前回执的平台只参与续期，不重复计算构建、请求和计时。

`finish` 在发布后生成独立的加密凭证，调用方通过 `publication-retention-days` 指定保留天数，应覆盖所需的报告区间。`report` 以原快照为准取得并核对平台样本，先上传加密观测，再单独生成公开摘要。报告重跑遵从原冻结时间及各平台回执来源。相同内容去重，互缺平台合并，冲突轮次整体排除。

工具按工作流清点所有可能生效的发布，包括重跑和部分发布。与独立凭证、观测核实后逐日说明未结束、没有发布、范围未知或路径缺失。示例至少需要 14 个已结束的完整日，允许不连续。普通统计保留有缺口的可信数据，保留模拟只回放完整日，使用原始时刻计算过期和续期。缺口期间不采集占用。四种模拟都不更改生产 GC。

### 从原运行补档

将原始 `snapshot.enc` 和各回执原尝试的 `sample-<system>.enc` 放在同一个目录。只在本机使用如下命令。使用原运行编号、实际发布尝试号（$publisher）、构建轮次（$round）、用途和可信公钥。重跑报告不改变前两项尝试身份。固定构建传入 `regular`，预热传入 `prewarm`。回执和发布计划都不能代替已生效的快照。

```fish
nixcache report backfill --repo owner/cache --run-repository owner/ci --run-id "$run_id" \
    --run-attempt "$publisher" --round "$round" --purpose regular --public-key "$public_key" \
    --input-directory "$originals" --artifact-key-file "$artifact_file" \
    --archive-directory "$XDG_STATE_HOME/nixcache/observations"
```

补档逐层建立权限为 `0700` 的目录，按运行仓库、运行编号和实际发布尝试分开，统计按原轮次合并。只保存 `0600` 的 `publication.enc` 和 `observation.enc`，长期保留，不上传。核实冻结时的数据不延长复验期限，不能产生写入资格。同轮已有相同内容时重复执行不会增加一次观测。详见[历史统计](adr/0021-query-observations-locally.md)和[观测范围](adr/0048-derive-observations-from-frozen-receipts.md)。

## 查询与回收

`--mode` 必须明确选择 `dry-run`、`apply` 或 `check-permissions`。执行和预览还须指定单次删除上限 `--max-deletions` 及以下两个保留天数，三项均为正整数，无默认值。每天按 24 小时计算。权限探测不接受这些数值。Action 的输入名去掉开头的 `--`。

| CLI 参数 | 适用范围与起算点 |
| --- | --- |
| `--retention-days` | 产物按新增、最近续期或重建的提交时间计算。未登记路径清单按 GHCR 创建时间计算，重建后还受重建时间保护 |
| `--snapshot-retention-days` | 已被替换的历史元数据快照按 GHCR 创建时间计算 |

恰好到期时两类对象都受保护。调整期限前先用相同参数预览，延长期限不能恢复已退出索引的路径。下例分别指定 3 天和 7 天。

统一发布与重建以生产清单提交成功为保留起点。账本按冻结时间登记续期批次，首次回读后把该批次关联到生产清单摘要，后续写入随账本保存该关联。GC 从完整版本列表核实原清单的服务端创建时间，取它与冻结时间中较晚者，计算产物保留边界。缺少原提交的创建时间时停止回收。删除对应历史版本前先保存校正结果，已被续期覆盖的批次无需继续跟踪。首次冻结起算的独立复验窗口保持不变。

```fish
set -l target --repo owner/repo --public-key "$trusted_key"
nixcache list $target --github-token-stored --all
nixcache list $target --github-token-stored --older-than 7d
nixcache gc $target --github-token-file "$token_file" --mode dry-run --max-deletions 100 --retention-days 3 --snapshot-retention-days 7 --report-format human
```

`list` 先按 `--system` 限定平台，其余条目条件取并集。`--all` 可以限定平台，不能与条目筛选混用。`--older-than 7d --newer-than 30d` 只匹配严格早于七天前且晚于三十天前的条目。两个边界使用同一个基准时刻，相等或颠倒会报错。`--min-size` 和 `--max-size` 包含端点，支持字节和以 1024 为基数的 `K`、`M`、`G`、`T`。`--flake-path` 和 `--attributes` 一起使用。任一属性求值失败都会列出错误并停止查询。

`list` 使用所选凭据从 GHCR 读取签名索引。GitHub Actions 只输出汇总。超过产物保留期后，仍被有效产物直接或间接引用的私有依赖继续受保护，包括相互引用的产物。保护不改写时间。官方与私有记录占用同一路径哈希时，续期与回收都拒绝覆盖依赖关系。下载与验收重试均不续期。

权限探测只删除专用的空版本。完整枚举后按编号重新读取，核对同一摘要、创建时间和全部标签。任何变化或读取失败都会停止删除。删除返回 404 仍视为失败，成功后分别复查包版本列表和注册表。

在独立的手动或定时工作流调用 [GC Action](../actions/gc/action.yml)。与构建、恢复和修复共用工作流级互斥组，覆盖上传、发布和回收全程。预览只需读取包和版本列表。执行回收和权限探测需要 `packages: write` 和包的 Admin 权限。向 Action 提供 `repo`、`github-token`、`artifact-key` 和 `mode`。执行和预览还需要 `public-key`、`max-deletions`、`retention-days` 和 `snapshot-retention-days`。

`gc --mode dry-run` 只预览，启用计量的 Action 交付只含初始化记录的上传日志。`gc --mode apply` 先核实当前索引、账本、版本归属和完整分页，再通过同一生产入口提交过期路径退出和待回收记录。有效依赖、仍在共享的正文、额外标签、格式无法识别和归属不明的版本均受保护。未登记的路径清单须验签并且超过产物保留期。历史元数据须有账本中被替换的摘要记录，已无标签、超过快照保留期且完整核验通过。历史快照不会延长正文的保留期。

只按版本 ID 删除，不删除包或 Blob。每次最多处理 `--max-deletions` 指定的版本数。历史快照预留一成名额，两类可互用余量。完整版本列表已无原 ID 和摘要，且按摘要实时 HEAD 返回 404 时才提交删除检查点。此项复核绕过本地元数据缓存。中断后按现状重试，已不存在的版本不重复计入本次删除量。公开日志只展示汇总，完整路径、摘要与诊断仅保存在加密附件。

GC Action 通过 `--sealed-report` 交付加密 JSONL 事件，公开摘要只包含计划和已确认的计数。工具分别记录索引与账本读取、版本枚举、候选核实、过期路径退出、删除与复核、检查点提交的用时及传输计量。删除请求串行执行，间隔一秒计入显式等待。中断时保留失败阶段的计量。

`nixcache gc --repo owner/repo --github-token-file "$token_file" --mode check-permissions` 只创建并删除空探测版本。

## 明确要求销毁整个缓存包时

仅在针对当前目标明确要求销毁时执行。整包删除覆盖全部平台、历史版本和归档正文。执行前确认已安排读取中断和数据处置。常规升级和索引重建均须保留缓存包。

1. 安排读取中断，停止相关读写和 GC，排空运行中和排队的任务，核对目标及授权范围。
2. 在本机执行 `nixcache delete-package --repo owner/repo --github-token-file "$token_file" --dry-run`，核对 `target`、`owner`、包 ID、可见性、版本总数和 `versionsById` 中每个版本的标签。空列表表示该版本没有标签。标签可能包含私有对象摘要，预览内容请保留在本机，GitHub Actions 只展示统计。出现 404、归属不明、版本清单不完整或目标不符时停止。零版本或只有新初始化标记时 `confirmation` 为 `null`，跳过删除。
3. 使用本次预览返回的确认值，单独执行 `nixcache delete-package --repo owner/repo --github-token-file "$token_file" --confirm "$confirmation"`。工具会重新核对目标，包、归属、可见性、版本或标签有变化时重新预览。核对与删除分属两个请求，期间须保持停写，完成后复查目标。
4. 仅在还需要原名重建时，先确认目标元数据与空包状态一致，再按[初始化流程](#初始化缓存包)核实私有性和匿名访问限制，逐平台构建、发布并完成完整验收后再恢复使用。

## 上传计量

给 `init` 和 `gc` 设置 `metrics: 'true'` 可逐次保存计量。CI 构建代理从启动时即在 `$RUNNER_TEMP/nixcache-uploads/stream.jsonl` 记录 GHCR 请求体。停止代理后用 `nixcache artifact seal metrics` 加密，在 `if: always()` 步骤仅上传 `metrics.enc`，附件名为 `nixcache-upload-build-<平台>-attempt-<尝试编号>`，保留 7 天。会话目录中的同名文件含私有路径，禁止上传。在独立的 `if: always()` 任务中调用 `report`，传入工作流使用的任务名。例如构建任务名为 `Build x86_64-linux` 时，传入 `build-prefix: Build`。

```yaml
permissions:
  actions: read
  contents: read
steps:
  - uses: ZihanType/nixcache-oci/actions/report@<发行标签>
    with:
      kind: metrics
      build-prefix: Build
      publish-job: 核对平台回执并统一发布
      round: ${{ needs.publish-index.outputs.round }}
      receipt-attempts: ${{ needs.publish-index.outputs.attempts }}
      public-key: ${{ vars.CACHE_PUBLIC_KEY }}
      repo: owner/repo
      github-token: ${{ github.token }}
      artifact-key: ${{ secrets.NIXCACHE_ARTIFACT_KEY }}
```

报告与验收并行读取同一发布记录。报告按已核实的平台和原尝试取回加密样本，与发布记录中的回执摘要逐一对照，汇总构建前覆盖率、私有实际复用率及全部缓存实际复用率。样本缺失时标明未知。完整的观测记录仅以密文交付。

独立初始化工作流的 `report` 使用 `kind: metrics` 和 `prepare-job: 初始化缓存`，名称与初始化任务名一致。`actions/init` 在启用计量后会自动保存各次尝试的日志，包括失败重试。回收报告使用 `gc-job`。步骤可以自由改名。

`upload-report` 按显式传入的任务名和平台前缀查询各次尝试。工具核对 Runner、执行起止时间和结论后，合并 GitHub 复制的同一次执行。取消或失败且已证实没有分配 Runner 的任务单列。重试上传按实际发送量分别累计。CLI `metrics --directory logs --expected sources.json --output uploads.json` 读取构建或发布来源子目录中的 `metrics.enc`，其他来源读取 `*.jsonl`。读取加密计量时还需传入目标仓库、运行信息和 `--artifact-key-file`。首次和重试都按 HTTP 客户端实际消费的字节统计。同一请求体跨平台或重试时，最长已发送前缀只计一次，其余为重复字节。统一发布的发送量包含索引根、变化分片、账本及生产清单，列为索引开销。两项均已计入总量。可选的 `sources.json` 是来源目录名到展示名称的映射。缺文件、附件与原作业不符、请求编号重复或日志截断时，报告给出可证实的下限并返回失败。此时只展示可核对的发送量，重复字节和索引开销标为未知。

机器报告与公开摘要使用相同的完整性判断。计量不完整时，`uploads.indexBytes`、`uploads.duplicateBytes` 和 `uploads.distinctBodies` 均为 `null`。

## 存储盘点

`nixcache inventory --repo owner/repo --public-key "$trusted_key" --github-token-file "$token_file" --output storage.json` 使用独立配置的签名公钥核实 GHCR 生产快照，按摘要核对路径清单及可枚举版本。工作流授予 `packages: read`，向 `report` Action 提供 `kind: inventory`、`public-key`、`repo` 和 `artifact-key`。盘点包含生产索引中的隔离路径，以便核实故障影响。Action 通过 `--sealed-summary` 指定公开摘要文件，此时 `--output` 只交付加密报告。摘要显示已核实的分类合计和固定的缺失原因，逐项失败记录留在加密报告内。

归档只发 HEAD，按压缩后摘要去重。单列生产 NAR、其他可读 NAR、生产快照和受控清单及配置、其他可枚举内容。无引用孤立对象、服务端后台保留和上传中间数据不在可观测范围。明细作为 `ghcr-storage-report-attempt-*` 加密保留 30 天。

读取最多并发八项，最多枚举两百页，每页一百个版本。单次尝试最长九十秒，临时错误额外重读至多两次。报告开始和结束时核对生产入口与版本首页。预算耗尽、对象校验失败或扫描期间版本变化都会保存部分报告并退出失败。只有读取成功且内容不同时才报告变化。

可用 `inventory --request-budget 60000` 或 `report` Action 的 `request-budget: '60000'` 调整单次统计的 HTTP 请求上限。该值必须是正整数，省略时沿用 30000 次。GHCR 与 Packages 的认证、分页、重定向、重试和最终复核共用预算，一个对象可能消耗多次请求。JSON 中的 `inventory.requests` 和 `inventory.requestBudget` 分别记录已用次数和上限。大型包可按历史用量留出余量，同时调整任务超时。上传计量不受此选项影响。

## 构建观测

为参与观测的 Action 设置 `observe: true`，在构建前按登记图记录已有路径。覆盖率固定在各平台 `ready` 成功时，内容以签名指纹核对。只有新增路径同时具备 Nix 复制事件、代理完整传输记录、本机私有签名和相符生产条目，才归入私有复用。同一次运行、同一尝试、不同 Runner 计作同轮跨机，较早尝试计作重跑。只查询、独立构建和来源不明的路径不会提高复用率。沿用旧平台回执只参加续期模拟。

构建期间上传量按 HTTP 客户端消费请求体的毫秒时间与 Nix 构建区间求交，包含失败和重试。传输重叠时间取各请求首尾正文分块区间的并集，精度为毫秒。单个分块可贡献字节却没有可测时长。压缩、等待响应、回读和提交元数据均不计入正文传输时间。收尾等待从构建进程退出到平台回执生成，包括排空和补漏。

分别记录目标发现、平台求值、输出选择、依赖遍历、索引加载验签、正式构建、排空、补漏及回执交付。可重叠阶段耗时不能相加。回执交付从 Nix 退出计至加密附件上传成功。构建通知延迟计算到本机核实候选为止，新路径复用已有正文时计入延迟，上传字节保持为零。漏通知、时钟倒退、后台失败后补漏但缺少成功时间，以及无法归因的上传计入未知样本。探针不计入复用和延迟。

平台 Summary 和加密观测记录的 `platforms[].performance` 分别列目标登记（含求值）、代理启动、本机已有路径遍历、Nix 运行、排空和收尾。收尾以 Nix 子进程退出和代理写成 `receipt.json` 为界，包含验收探针。回执加密到平台上传动作结束另外计时，包含随附样本处理。核对回执与统一续期、冻结、只读恢复和验收在各自动作中显示。整轮续期及冻结从取回材料开始，到本轮冻结核对完成，包含两者之间的串行等待。重跑只恢复快照时不重算续期。调度方从 Actions 的作业起止时间取并行区间与整轮用时，排队单列。

路径数排除探针。实际复制、构建前覆盖、本地已有和上传可以重叠。完整回执没有新上传时作为完全命中候选，有新上传且构建前覆盖过半私有路径时归为日常增量，其余有新上传的样本归为冷构建。该分组只描述工作量，比较完全命中时仍须以受保护记录核实输入相同。部分回执和没有业务路径的样本不分组。

远端操作以原生客户端开始发送请求的时间归入阶段。重试按实际退避次数统计。显式等待汇总读取、上传重试及标签可见性等待，各请求用时相加，可能相互重叠。

GHCR 清单读取、正文 HEAD 和正文下载分别记录请求总数和不同资源数，包含初始化标记、配置对象与分段读取。计数在 OCI 客户端请求边界进行，客户端内部跟随重定向只算一次。另列写请求，实际发送字节来自上传日志。读取权限签发、Packages API 和官方缓存不计入上述三类。每个平台及阶段的资源分别去重，不能把这些去重数相加当作整轮唯一归档数。实际验收按快照归档身份另行核对。

设置 `--operations` 后，原生工具将请求类别、资源名散列、响应状态、耗时和显式等待追加到 Runner 私有日志。禁止上传此文件和明文样本。平台汇总与回执摘要绑定后随加密观测记录保留。传输、冻结和验收的汇总见相应作业 Summary。

`nixcache report overview $report --days 14 --html cache.html` 同时显示用途、平台、路径数、未压缩字节、时间分位数、上传量和存储。使用相同报告内的运行与尝试编号匹配本轮窗口，按同一平台、输入组和缓存组对照多轮样本。缓存组核对捕获范围内的构建前覆盖和本地已有路径。分组序号仅在当前报告内有效。评估并发、合批和最大等待时间时同时核对样本数和整轮耗时。
