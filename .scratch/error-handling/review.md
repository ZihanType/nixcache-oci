# nixcache 三仓错误处理审查

初次审查有 29 类，其中 18 类已复现。后续按操作手册复核并实测 P11，当前定位到 **30 类**独立缺口，其中 **19 类**已用本地回环服务、合成数据或故障替身复现，另 **11 类**依据代码路径判断。包括已知的本机刷新 500 诊断缺口。排除 v19.0.1 已修复的启动失败附件遗漏。相同原因经过多个仓库时只算一次。数字表示本轮审查下限，不代表生产事故数或安全漏洞总数。

审查基准为 nixcache-oci 的 04886a5、public-nix-ci 的 87a4e0d 和 nix-configs 的 8e2653c。实测只说明所列故障条件成立，未在远端生产包上注入故障，凭据测试只用模拟程序。

## 建议顺序

1. 先防止错误写入和误报成功。优先处理 R01 的远端存在性证明、R02 的空包初始化、R03 的权限探测和 C01 的一次性复验。
2. 修正清单分类、令牌服务重试和旧会话撤销。补齐 P01 的按调用诊断，避免下一次刷新失败后无法追溯。
3. 逐步补全其余诊断，特别是附带诊断失败改变原退出码的 C03。公开 CI 只显示允许的字段，外部原始输出仅加密交付。

## 按主要修复位置归类

每条故障链只出现一次。统计按需要改动的业务边界划分，外部程序由哪种语言编写不影响归类。

| 主要位置 | 数量 | 编号 | 具体责任 |
| --- | ---: | --- | --- |
| Rust | 21 | R01–R12、P03–P11 | 远端核实、错误分类、来源保留、恢复、凭据及代理健康判断 |
| Shell | 4 | C02、C03、C06、P02 | 诊断采集范围、保留原始退出码、告警与命令状态 |
| JavaScript | 1 | C01 | 区分正常跳过与复验操作失败 |
| 多个环节 | 4 | C04、C05、C07、P01 | Nix 事件流与 Shell 交付，工作流跳步与代理收尾，代理响应与终端及服务配置 |

## 修复边界

语言归类描述发现问题时的实现位置。修复按业务职责归属。通用 Rust 工具接收各操作的参数，完成证据核实、缓存操作、错误处理与诊断。调用方用配置或独立的 JavaScript 步骤选择参数，工作流直接调用工具。策略脚本不包装 Rust 命令，不改写其结果。

## 迁移后各环节的责任

下面是目标设计。迁移不能代替已有 Rust 逻辑的修正，实施前仍须逐项确认反例与控制组。

| 编号 | Rust 负责 | 仍由调用方或平台负责 |
| --- | --- | --- |
| R01–R12 | 修正现有远端核实、初始化、删除权限探测、分类、重试、恢复和诊断 | 提供本次操作的目标、来源和策略参数 |
| P03–P11 | 修正代理上游读取、分段校验、锁、凭据和会话的错误处理 | 系统凭据库与文件系统执行实际操作 |
| P01、P02 | 按调用隔离状态和错误，解析代理结果，展示故障并保留命令原始结果，清理到期记录 | Home Manager 显式指定诊断位置，系统服务负责启动 |
| C01 | 区分复验领取成功、正常跳过、操作失败，分别报告请求未发出和结果未知，保护首次领取及原始错误 | 仓库提供作业及运行身份。工作流隔离查询、写包、调度权限，直接调用操作。平台请求失败必须可见 |
| C02、C03、C06 | 将准备阶段纳入诊断，区分下载故障与材料缺失，保留业务退出状态及安全告警 | 工作流向相应操作授予附件访问权，转交成品和实际交付状态 |
| C04、C05 | 分开记录 Nix 退出结果、事件流完整性和后处理故障，密封日志，核实该平台的交付条件 | 工作流上传已密封的附件，保留平台实际运行结果 |
| C07 | 幂等收尾，检查会话、保存尚未交付的故障，避免重复密封 | 工作流在跳过捕获时仍安排收尾。如果 Runner 整机消失，无法依靠本机收尾恢复未交付的信息 |

每项回归测试要定位原来出错的判断，核实其已由 Rust 接管或删除，原反例仍须从原入口执行。属于平台调度的漏调用还要直接检查工作流在前序失败时能否实际调用工具。每项都要验证工具输出与实际运行结果一致。调用方的独立策略脚本只生成输入。参数生成本身的失败由该步骤明确报告。工具接手后，脚本不再解析工具的诊断、决定缓存操作是否成功或发起第二次尝试。

## 哪些错误能在编译时阻止

共同问题是后续操作需要的区别在上游已经消失，或接口允许调用者在证据不足时继续。优先收紧已有业务类型的构造入口和消费接口。下表列出设计取舍与验证边界，运行时检查仍须单独验收。

| 反例 | 适用的 Rust 约束 | 编译器能阻止什么 | 仍要实测什么 |
| --- | --- | --- | --- |
| R01–R03　用薄弱证据批准操作 | 以 `CheckedIndex`、`EmptyIndex`、`ConfirmedAbsent` 为参照。只允许负责核实的模块构造本次操作需要的证据，把仓库与对象身份绑定在证据内 | 本地副本、单个版本 ID、普通版本列表和布尔值不能直接授权成功。调用方不能自行构造证据 | 核实入口确实访问了远端，摘要与长度匹配，列表完整，错误响应未放行。权限探测不能复用普通 GC 的“已不存在即完成”规则 |
| R04、R05、P03–P05、P11　可以采取不同措施的情况过早合并 | 用具名枚举和 `Result`。沿用 `Manifest`、`Status`、`Decision` 等业务概念，区分操作结果与读取失败。逐项匹配，不设通配分支 | 增加或遗漏变体时，未覆盖的分支报错。不能把普通失败直接当成已确认缺失传入修复 | 权限、限流、冲突和断流的具体映射。写全分支也可能分错类 |
| C01、R06　顺序混乱或重复执行 | 使用已有角色和业务状态类型，私有构造、一次性资格按值消费，不实现 `Copy` 或 `Clone`。重试只接收核实后的恢复材料 | 同一进程内重复使用同一份资格，或在准备阶段调用仅对已核实状态开放的操作 | 跨进程重跑、请求可能已生效、响应丢失和超时。依靠原账本与回查，禁止依靠内存状态判断远端一定执行过 |
| R07–R12、P06–P10　来源和并列错误丢失 | 错误变体要求携带具体来源或预期值与实测值。复用 `error2` 和已有失败列表。将局部处理集中在能判定恢复结果的边界 | 构造时漏字段、跨类型隐式转换以及未处理的 `#[must_use]` 结果 | 观察到的每个原因都进入合适的通道。错误本身可能未被构造，或者被显式丢弃。独立清理步骤是否都被执行仍须检查 |
| C02–C07、P01–P02　业务结果被诊断或平台覆盖 | 让单一操作入口保管原结果。附带诊断接收借用，不取得改变业务结果的权限。必需构建失败诊断的成功交付是该平台参与部分发布的前提 | 可限制接受任意退出码、用任意附件路径代替成功交付证据的调用 | 任务能否启动、收尾能否运行、附件是否可解密、写满磁盘及进程中断时是否仍保留原始结论 |

### 本次可行性检查

- 仓库既有的 `test/test-domain-boundaries.py` 通过 27 项接口反例和 1 项必须使用结果的检查。
- 独立临时类型样例验证了错用实参、外部构造私有证据、非穷尽匹配、重复消费、漏填错误字段和丢弃标注结果均被拒绝。该样例仅证明设计手段可行，不计为以上业务缺口已经修复。
- 两项反证均能编译。显式调用 `.ok()` 可以抹去失败，穷尽匹配后仍可把冲突与缺失映射到相同值。只让小范围代码负责建立证据、分类和最终交付。对这些入口保留故障测试，其他调用者受接口约束。

### 分批检查丢弃错误的方法

按 [ADR 0043](../../docs/adr/0043-error-propagation.md#只取成功值) 分批收紧。以下数量来自启用前的工作区副本。首批 `Result::ok` 限制已在工作区启用。直接返回 `Option` 的函数由语法测试另行检查，要求逐个说明正常缺省的含义。命中数量用于安排审查，不计入 30 类故障。

1. 先检查 `Result::ok`。在副本中对三个 crate 的所有本机目标运行 Clippy，按源码位置去重后有 35 处直接调用，另有 3 处 `tokio::try_join!` 调用因宏展开命中。逐处判断是否应当保留类型化错误。不要机械补理由，也不要把 `.ok()` 改写成同样丢失原因的匹配。
2. 下一批分别审查 `Result::unwrap_or` 和 `Result::unwrap_or_default`，各有 1 处。只配置 `Result` 的方法。对 `is_ok`、`is_err` 暂时保留已有的针对性检查。两者在项目源码及测试中合计命中 278 处，包含预期失败的测试断言。
3. 工作区用 `disallowed_methods` 在本机给出警告，由现有 CI 的 `-D warnings` 拒绝。用 `allow_attributes_without_reason` 拒绝省略理由，同时审查已有的其他 `allow`。用 `unfulfilled_lint_expectations` 拒绝过期的例外。

本机实测能拦截直接调用、`Result::ok(x)`、`filter_map(Result::ok)` 和先取得函数再调用的写法。同名自定义方法不受影响。给单条 `let` 写理由后，后一条未说明的调用仍会失败。空字符串、全空白字符串、一个函数级标注覆盖两次调用都能通过原生检查。扩展[现有语法测试](../../crates/nixcache-core/tests/propagation_syntax.rs)覆盖这些反例，并保留单条统计语句和第三方宏的正例。

## 逐批修复与回归验证

下表是建议的实施顺序。已复现的 19 类先把最小反例纳入测试。其余 11 类先验证失败是否可达，并设计能排除误报的对照组。每组先证明测试能在修复前失败，再验证修复后的正反两条路径。仅检查进程返回值无法证明远端状态正确。

| 顺序与范围 | 改动 | 合入前必须核对 |
| --- | --- | --- |
| 1　R01–R03 | 沿用 `Access<R>`、`EmptyIndex` 和既有完整版本枚举。将读取本地内容与实时核实远端对象分开，确保写入及回查所需的结果只能从核实入口取得。 | 在 `test/test-domain-boundaries.py` 增加禁止用未核实材料授权操作的编译反例。用 `test/cache-e2e.py` 和 `test/publication.py` 模拟空缓存、暖缓存、短页、标签前移和 DELETE 404。断言实际 GET、PUT、DELETE 次数，未核实不得写空索引或生成发布记录。 |
| 2　R04、R05、P11 | 以现有 `Manifest`、`Status`、`Decision` 和代理健康状态为起点，按各操作语义穷尽判断冲突、鉴权、临时错误和未命中。 | 用两份均有效的清单验证冲突分类。发起令牌交换的请求和等待者都保留 429、503、403 的区别及预算。对比分段总长冲突、断流和普通 200，检查包装器是否仍允许回源。 |
| 3　C01、C02、C07 | 独立核对复验候选。将诊断采集提前至附件下载和打开之前。捕获跳过时检查代理是否还有未交付的故障。 | 在 `reverify.test.mjs` 和 Action 端到端用例断言 POST 次数、失败结论、计划及附件。覆盖一项查询失败、另一项成功的批次。成功项仍能调度，失败项不得伪装成过期、已领取或无候选。 |
| 4　C03–C06 | 将 Nix 退出、后处理结果、必需构建失败诊断和附带诊断分别保存。将现有 `diagnosed` 和 `seal_diagnostic` 的职责迁入 Rust，删除重复的脚本处理。 | 用 0、非零退出码和信号叠加磁盘写满、密封或上传失败。真正解密成品核对内容。缺必需诊断只排除故障平台。附带诊断失败只告警，保留业务退出码和有效回执。 |
| 5　P01–P04 | 由 Rust 为每次调用保留自己的错误原因和状态。本机入口用 Rust 解析响应，执行故障决策并交付提示。Home Manager 传入本机故障记录目录。 | 在 `test/personal_proxy.py` 复现 A 失败、B 成功交错，检查两次操作原因互不干扰。验证目录和文件权限、过期及总量清理、只读目录和旧服务关闭。交互成功命令不重放，非交互及已确认完整性故障仍失败。 |
| 6　P05–P10 | 清理与旧会话撤销尽量执行每个独立步骤，汇总失败。凭据工具只暴露安全的动作和退出状态。 | 用模拟凭据库覆盖 1 个失败与 6 个正常会话，凭据已删后重试注销，查找和恢复同时失败。非竞争锁错误不能伪装为忙。外部哨兵不得出现在公开输出。 |
| 7　R06–R12 | 复用 `error2`、`Cause`、`Failures` 和专用诊断通道。保存首次错误、恢复结果、各平台拒收、预期和实测值。 | 回查成功也保留首次故障，回查失败则两者可见。覆盖无效 JSON、非 UTF-8 输出、恢复后成功、多个错误共存。终端、公开日志和密文分别断言。禁止出现凭据和私钥。 |

### 持续检查

1. 编译反例只检查类型能保证的顺序与权限。首次读取以后远端可能变化，要用回环服务按请求次序注入故障。
2. 保留现有 4096 种依赖图穷举。另将响应丢失、暖缓存、漏页、重试后成功和并发覆盖编排成可重放的操作序列。每一步对照独立的远端状态及预期副作用，失败保留种子和最短操作序列。
3. 新错误分支须明确重试或停止、允许的副作用、对外退出状态及诊断去向。公共侧通过实际 Shell、Node 和发行工具交付并解密，使用合成哨兵检查公开输出。正常无故障时不能产生多余的诊断附件。
4. 将用例接入工具仓库现有静态检查、单测和回环端到端门禁，以及公共仓库构建前的 Node 测试。新增故障必须有回归用例。不能只依靠搜索 `.ok()`、`catch` 或 `|| true` 来判错。

这些检查降低复发风险，不能证明任意网络、磁盘或服务端故障都已覆盖。上述修复尚未随 v19.0.1 发布。

## Rust 发布、捕获、验收与维护（12 类）

### R01　本地清单代替远端存在性证明（实测）

回环服务返回 201 但没有保存新清单，旧标签不变。不开缓存时提交失败。仅加全新 --metadata-cache-dir，读取旧标签 5 次、远端目标摘要 0 次，却生成了成功记录。删除已入库历史清单后，同样的暖缓存使 recover 和 full 验收通过。整个服务不可达仍会失败。

要求远端存在证明的回查必须绕过内容缓存。覆盖冷缓存、暖缓存、删除后重验和响应丢失。默认公共发布与验收未传这个参数。

[crates/nixcache-ghcr/src/client/manifest.rs:219](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/client/manifest.rs#L219) · [crates/nixcache-ghcr/src/client/manifest.rs:660](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/client/manifest.rs#L660) · [crates/nixcache/src/round.rs:252](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/round.rs#L252) · [crates/nixcache/src/snapshot.rs:467](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/snapshot.rs#L467)

### R02　版本短页可让非空包初始化空索引（实测）

模拟含两个版本的私有包，去掉生产标签，保留旧清单。完整列表触发拒绝且零写入。只将版本页改为只列标记，声明总数仍为 2，init 退出 0 并写入空索引。旧清单仍在。

复用完整枚举与包计数复核。只要总数、归属、标记或枚举结果不一致，在任何初始化写入前停止。

[crates/nixcache/src/init.rs:133](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/init.rs#L133) · [crates/nixcache/src/init.rs:193](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/init.rs#L193) · [crates/nixcache/src/init.rs:242](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/init.rs#L242) · [crates/nixcache-ghcr/src/backend/ghcr.rs:382](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/backend/ghcr.rs#L382) · [crates/nixcache-ghcr/src/backend/ghcr.rs:548](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/backend/ghcr.rs#L548)

### R03　GC 权限探测误报删除成功（实测）

模拟 DELETE 404。探测项仍在列表时命令失败。包声明 3 个版本，随后成功短页只列另 2 个版本时命令退出 0，探测标签、清单和版本均仍存在。仅涉及 check-permissions。

保存删除响应状态，核对列表完整性与探测项实时存在性。常规 GC 的删除复核路径不同。

[crates/nixcache-ghcr/src/client/retention.rs:171](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/client/retention.rs#L171) · [crates/nixcache-ghcr/src/backend/ghcr.rs:624](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/backend/ghcr.rs#L624) · [crates/nixcache-ghcr/src/backend/ghcr.rs:668](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/backend/ghcr.rs#L668) · [crates/nixcache-ghcr/src/backend/ghcr.rs:728](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/backend/ghcr.rs#L728)

### R04　路径清单冲突被判为缺失（实测）

同一路径、同一归档存在两个有效清单。把规范标签改指另一份后，验收失败但计为 missing=1、conflict=0。未发现覆盖已有清单的证据。

让查询返回具体业务结果，区分原件存在、缺失、标签冲突和读取失败。用两份均有效的清单回归。

[crates/nixcache-ghcr/src/client/path.rs:140](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/client/path.rs#L140) · [crates/nixcache/src/snapshot/checks.rs:424](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/snapshot/checks.rs#L424)

### R05　令牌交换临时失败被永久拒绝（实测）

首个上传请求触发令牌交换，令牌端点只返回一次 503 或 429 随即恢复。捕获退出 1，没有发出回执，失败记录显示第 1 次就选择 reject。普通上传返回一次 503 则能重试成功，令牌 403 保持拒绝。

复用现有业务分类，在原预算内重试。对比 503 后恢复和 403 持续拒绝。

[crates/nixcache-ghcr/src/token.rs:303](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache-ghcr/src/token.rs#L303) · [crates/nixcache/src/nix/exporter.rs:55](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/nix/exporter.rs#L55) · [crates/nixcache/src/nix/exporter.rs:195](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/nix/exporter.rs#L195) · [crates/nixcache/src/snapshot/checks.rs:89](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/snapshot/checks.rs#L89) · [crates/nixcache/src/server/build/upload.rs:305](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build/upload.rs#L305)

### R06　提交回查时丢弃首次错误（实测）

模拟实际入库后提交响应丢失，回查成功，但显式开启诊断仍没有诊断文件。静态检查另见重建即使回查失败也可能丢失提交错误。普通发布两步均失败时已保留两者。

成功恢复时保留附带诊断。失败时保留两个原因。不要重放 PUT。

[crates/nixcache/src/round.rs:218](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/round.rs#L218) · [crates/nixcache/src/rebuild.rs:453](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/rebuild.rs#L453)

### R07　重建时丢失官方请求状态和来源（静态）

官方查询非 404 状态被合并为通用状态错误，超时和传输失败也失去来源。

保留状态码和可安全显示的底层原因。分别覆盖 403、429、503、超时和 404。

[crates/nixcache/src/nix/official.rs:164](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/nix/official.rs#L164)

### R08　捕获失败只剩粗分类和会话状态（实测）

给原生工具传入只有一个左花括号的构建报告，失败详情只有 scope 阶段和 Json 类别，客户端报告会话返回状态 0。原始解析错误和行列消失。没有发出成功回执。

代理写入失败分类时同步保留私有传播链和结构化位置。覆盖坏 JSON 和不可读报告。

[crates/nixcache/src/server/build/capture.rs:298](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build/capture.rs#L298) · [crates/nixcache/src/server/build/capture.rs:759](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build/capture.rs#L759) · [crates/nixcache/src/server/build/capture.rs:778](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build/capture.rs#L778) · [crates/nixcache/src/server/build/graph.rs:531](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build/graph.rs#L531)

### R09　部分外部 Nix 命令失败丢失标准错误（静态）

流式 dump-path 将标准错误接到空设备，探针执行器读取后只保留程序和状态。

复用私有二进制输出通道。用非 UTF-8 合成样本验证只在加密内容可恢复。

[crates/nixcache/src/nix/exporter.rs:600](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/nix/exporter.rs#L600) · [crates/nixcache/src/server/build.rs:64](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build.rs#L64) · [crates/nixcache/src/error.rs:58](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/error.rs#L58)

### R10　后台路径查询出错降级后无完整记录（静态）

预加载或后台 path-info 错误被当作无候选、跳过或中止扩展。收尾成功时，无法看出此前解析失败和降级原因。

保留收尾补漏。注入退出成功但 JSON 无效且无标准错误的首次查询，确认有附带诊断。

[crates/nixcache/src/server/build.rs:488](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build.rs#L488) · [crates/nixcache/src/server/build.rs:577](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build.rs#L577) · [crates/nixcache/src/server/build.rs:628](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build.rs#L628) · [crates/nixcache/src/server/build/capture.rs:750](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/build/capture.rs#L750)

### R11　发布计划生成前的后续错误可覆盖已拒收平台明细（静态）

已有平台被拒收且仍有其他可用回执，随后官方查询或准备索引失败，未封存计划也未带上此前的拒收明细。全部拒收时另有保护。

将逐平台拒收和后续失败一并保留。覆盖一个平台拒收、另一平台进入准备后失败。

[crates/nixcache/src/round.rs:637](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/round.rs#L637) · [crates/nixcache/src/round.rs:736](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/round.rs#L736)

### R12　NAR 校验失败缺少预期与实测证据（静态）

流式导出和归档验收已计算出原始长度或摘要，不一致时构造的错误没有相应数值字段。拒绝行为仍有效。

保留预期和实测值到私有诊断。覆盖短输出、同长度错摘要，公开日志保持受限。

[crates/nixcache/src/nix/exporter.rs:630](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/nix/exporter.rs#L630) · [crates/nixcache/src/snapshot/archives.rs:72](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/snapshot/archives.rs#L72) · [crates/nixcache/src/snapshot/archives.rs:292](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/snapshot/archives.rs#L292) · [crates/nixcache/src/validation.rs:205](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/validation.rs#L205)

## Action 和公共 CI（7 类）

### C01　复验领取或调度失败仍报成功（实测）

领取返回 23，脚本却返回 0 和空计划。一次性领取已成功后，派发前查询返回不可解析的内容，也返回 0，没有发送 POST。摘要虽有提示，后续自动复验机会可能耗尽。

分别处理已过期、已领取、查询失败和派发结果不明。汇总操作失败并保留非零退出，避免盲目重发。

[nix-cache/reverify.mjs:159](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/nix-cache/reverify.mjs#L159) · [crates/nixcache/src/snapshot/repair.rs:314](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/snapshot/repair.rs#L314) · [.github/workflows/repair-nix-cache.yml:124](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/.github/workflows/repair-nix-cache.yml#L124)

### C02　下载和打开运行附件早于诊断采集（实测）

模拟 gh 超时退出 17，计划或输入下载失败无诊断。原生工具恢复截断快照只剩固定提示与计时，直接启用诊断则能看到截断原因和传播位置。

将准备、下载、解密、恢复纳入同一私有诊断范围。区分回执不存在与下载出错。

[actions/finish/prepare.sh:22](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/finish/prepare.sh#L22) · [actions/finish/prepare.sh:80](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/finish/prepare.sh#L80) · [actions/restore-snapshot.sh:3](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/restore-snapshot.sh#L3) · [actions/verify/download.sh:15](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/verify/download.sh#L15)

### C03　附带诊断写入失败改变捕获结果（实测）

模拟复制轨迹时磁盘写满，捕获成功 0 和失败 23 均变成 1，密封也未执行，成功回执无法交付。

独立处理附带诊断错误，保留原状态和回执路径，发出固定告警。

[actions/private-run.sh:43](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/private-run.sh#L43) · [actions/capture/action.yml:71](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/capture/action.yml#L71)

### C04　事件流写失败时丢失 Nix 原因（实测）

阻止创建 events.pending，模拟 Nix 退出 42。失败密文可解密，但只含平台提示，原始失败和缺失告警均不可见。

记录写入错误与日志完整性，给出固定告警。能保留的外部输出只能加密交付。

[nix-cache/build-log.mjs:9](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/nix-cache/build-log.mjs#L9) · [nix-cache/build-log.mjs:59](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/nix-cache/build-log.mjs#L59) · [nix-cache/private-run.sh:41](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/nix-cache/private-run.sh#L41)

### C05　Nix 成功后处理失败会删除完整日志（实测）

预置 build.json 使独占创建失败。Nix 已成功，最后仅保留后处理 EEXIST 密文，完整事件和计时文件消失。

按 Nix 自身退出状态交付已经写完的日志，独立报告后处理故障。

[nix-cache/build-systems.mjs:180](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/nix-cache/build-systems.mjs#L180) · [nix-cache/build-systems.mjs:189](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/nix-cache/build-systems.mjs#L189) · [nix-cache/private-run.sh:17](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/nix-cache/private-run.sh#L17) · [.github/workflows/build-nix-cache.yml:330](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/.github/workflows/build-nix-cache.yml#L330)

### C06　成功命令的固定告警被抹除（实测）

模拟成功进程发出诊断写入告警，私有封装清空了输出。GC 审计文件写入失败的告警也会经过此路径，未在真实 GC 上制造磁盘故障。

单独传递允许公开的结构化告警。不要将标准错误直接输出到公开日志。

[actions/private-run.sh:20](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/private-run.sh#L20) · [actions/private-run.sh:39](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/private-run.sh#L39) · [crates/nixcache/src/diagnostic.rs:145](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/diagnostic.rs#L145) · [crates/nixcache/src/gc_report.rs:36](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/gc_report.rs#L36) · [actions/gc/action.yml:106](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/gc/action.yml#L106)

### C07　跳过捕获阶段时缺少代理诊断兜底（静态）

预加载成功后登记失败，或就绪后 Nix 被信号中断而没有生成失败目标，均可能跳过捕获。代理先前留下的独立诊断没有读取者。

停止代理时检查尚未交付的诊断，避免重复上传。v19.0.1 仅覆盖代理启动步骤本身失败。

[.github/workflows/build-nix-cache.yml:244](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/.github/workflows/build-nix-cache.yml#L244) · [.github/workflows/build-nix-cache.yml:293](https://github.com/ZihanType/public-nix-ci/blob/87a4e0dd5a3014ede47a991ac20f474638c9b7de/.github/workflows/build-nix-cache.yml#L293) · [actions/proxy/action.yml:101](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/proxy/action.yml#L101) · [actions/proxy/session.sh:127](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/proxy/session.sh#L127) · [actions/private-run.sh:46](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/actions/private-run.sh#L46)

## 本机代理与凭据（11 类）

### P01　刷新时丢因且并发状态串用（实测）

两个不同的 HTTP 500 都只显示通用提示。真实回环代理上，A 刷新失败后 B 成功，A 的失败位保留，`remote_error` 却变成空值。launchd 未指定诊断输出，两次历史 500 的具体原因无法从现有证据恢复。

按调用保存类型化原因，包装器显示允许的摘要并给出本机诊断位置。覆盖 A 失败、B 成功的交错。

[nix/cache-control.sh:252](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/nix/cache-control.sh#L252) · [crates/nixcache/src/server/proxy.rs:143](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/proxy.rs#L143) · [crates/nixcache/src/server/proxy.rs:195](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/proxy.rs#L195) · [nix/home-manager.nix:225](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/nix/home-manager.nix#L225)

### P02　命令成功后忽略明确的代理故障（实测）

Bash 桩返回 HTTP 200，且本次 `remote_connected` 为假。默认交互模式退出 0，没有告警。非交互模式和完整性故障均会拒绝。

保留已成功命令不重放的约束。将本次明确故障与切换期间旧服务不可达分开提示。

[nix/cache-control.sh:240](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/nix/cache-control.sh#L240) · [nix/cache-control.sh:482](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/nix/cache-control.sh#L482) · [crates/nixcache/src/server/health.rs:92](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/health.rs#L92)

### P03　上游故障只剩网关错误（静态）

普通转发遇到最终 403、读取 narinfo 正文出错、206 范围不符时直接返回 502。普通流中断也缺少服务端来源记录。

保留已去除 URL 的状态和来源。覆盖 403、断流和范围不符，同时保留正常 404 语义。

[crates/nixcache/src/server/proxy.rs:291](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/proxy.rs#L291) · [crates/nixcache/src/server/proxy.rs:580](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/proxy.rs#L580) · [crates/nixcache/src/server/proxy.rs:598](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/proxy.rs#L598)

### P04　narinfo 解析错误被合并（静态）

缺少字段和数值错误都会变成通用完整性故障。阻断回源仍有效。

保留安全的解析类别和错误链。用缺字段、坏数值分别验证，不把原文地址写入日志。

[crates/nixcache/src/server/health.rs:146](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/health.rs#L146) · [crates/nixcache/src/server/proxy.rs:262](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/proxy.rs#L262)

### P05　残片锁 I/O 错误被归为占用（静态）

非竞争锁错误也可能计为正在下载，清理可误报成功，注销只提示忙。

只将 WouldBlock 归为占用，注入其他锁错误时保留具体 I/O 来源。

[crates/nixcache/src/server/partial.rs:141](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/partial.rs#L141) · [crates/nixcache/src/server/partial.rs:254](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/partial.rs#L254) · [crates/nixcache/src/server/personal.rs:103](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/personal.rs#L103)

### P06　旧会话撤销不完整（实测）

在模拟目录中，首个条目不可删除，后续 6 个正常会话文件都未清理。另据源码，登录保存新凭据后若回读失败，现有会话撤销还未执行。

独立尝试撤销所有旧会话并汇总失败。覆盖凭据已写入而回读失败的情况。

[crates/nixcache/src/server/personal.rs:188](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/personal.rs#L188) · [crates/nixcache/src/server/personal.rs:233](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/personal.rs#L233) · [crates/nixcache/src/server/personal.rs:259](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/personal.rs#L259)

### P07　macOS 注销重试可能持续失败（静态）

第一次已删凭据但残片忙，第二次删除已不存在的凭据仍返回失败。锁定的 security-framework 3.7.0 对不存在项返回 errSecItemNotFound。

仅将确定的不存在视为删除已完成。覆盖忙后重试和授权拒绝。未操作真实钥匙串。

[crates/nixcache/src/credentials.rs:140](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/credentials.rs#L140) · [crates/nixcache/src/server/personal.rs:233](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/personal.rs#L233)

### P08　外部凭据工具失败原文直达终端（实测）

用模拟凭据程序让 clear 退出 27，标准输出和错误两个哨兵都出现在调用方，退出细节被折叠。store 同样继承标准错误。没有使用或发现真实凭据泄漏。

隔离外部输出，保留动作和退出码或信号。用合成哨兵验证 store、lookup、clear。

[crates/nixcache/src/credentials.rs:164](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/credentials.rs#L164) · [crates/nixcache/src/credentials.rs:193](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/credentials.rs#L193) · [crates/nixcache/src/credentials.rs:205](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/credentials.rs#L205)

### P09　会话文件 I/O 故障误报为已撤销（静态）

读取元数据遇到权限问题也会让服务按撤销退出。析构时删除失败不报告。

保持停止服务，区分正常删除、替换、拒绝访问和清理失败。

[crates/nixcache/src/server/personal.rs:323](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/personal.rs#L323) · [crates/nixcache/src/server.rs:460](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server.rs#L460)

### P10　恢复钥匙串交互状态时覆盖查找错误（实测）

模拟程序中，单独查找失败可见 credentials.rs 的原因。叠加恢复状态失败后只剩恢复错误。

两个故障均保留。覆盖查找与恢复同时失败，禁止输出凭据。

[crates/nixcache/src/credentials/keychain.rs:16](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/credentials/keychain.rs#L16) · [crates/nixcache/src/credentials.rs:115](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/credentials.rs#L115)

### P11　官方分段总长冲突仍允许降级（实测）

回环上游按请求范围返回 206，但把总长从 8,388,608 改成 8,388,609。私有诊断确认总长改变，代理返回 502 且本次 integrity_error=false，调用方仍能进入回源菜单。没有观察到错误字节被接受。

按操作手册把确定的分段校验冲突归为完整性故障。区分连接中断、无冲突的先短读后恢复和上游忽略范围返回 200。

[crates/nixcache/src/server/download.rs:148](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/download.rs#L148) · [crates/nixcache/src/server/download.rs:266](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/download.rs#L266) · [crates/nixcache/src/server/health.rs:179](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/crates/nixcache/src/server/health.rs#L179) · [nix/cache-control.sh:491](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/nix/cache-control.sh#L491) · [docs/operations.md:286](https://github.com/ZihanType/nixcache-oci/blob/04886a58a747babb3e92d42b9b3869856ab48849/docs/operations.md#L286)

## 不计入总数的两项观察

- auth status 只核实包和元数据，成功文案却声称归档均可读。建议收窄描述，这一项单独视为提示问题。
- snapshot/cache.rs 只在验收最终失败时取出前序代理故障。尚未验证 Nix 是否会在此处自行重试并成功。
