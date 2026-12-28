# 工单 13 收尾补查与部分回执复审

2026-12-28。工具仓审查终点为 `59cfbf3`，公共 CI 仓为 `e8f96ed`。以下按审查维度保留原文和行号，各自末尾记录处理结果。

## Standards

本地只读复审覆盖 `nixcache-oci` 的 `2f52439..59cfbf3` 和 `public-nix-ci` 的 `e6daf94..e8f96ed`。两个工作树均为 `integration/platform-publication`。分别执行了 `git diff --merge-base <固定点>`、`git ls-files --others --exclude-standard` 和 `git log <固定点>..HEAD --oneline`。工具仓涉及 20 个文件、7 个提交，公共仓涉及 11 个文件、1 个提交。两仓均无未跟踪文件。以下行号指上述两个审查终点。未运行测试或访问线上环境。

依据包括两仓的 `AGENTS.md`、本机 `develop/index.md`、`develop/rust/index.md`、领域术语与相关 ADR、工具仓 `docs/agents/`、`docs/operations.md`、`docs/releases.md` 及公共仓 `nix-cache/README.md`。工具仓 Rust 路径均相对 `crates/nixcache/src/`。

### 书面规范及文档差异

1. **中 · 公共仓未说明图外依赖也可能向官方发送哈希。** 公共仓 `.github/workflows/build-nix-cache.yml:258` 和 `nix-cache/README.md:3` 已切换到 v14.0.2。该 README 第 130、157 行仍只介绍“仅有第三方签名”的查询，并写“超时、查询失败或签名无效时按需私有上传”。工具仓 `docs/adr/0006-verify-official-substitutes.md:5,11` 和 `docs/operations.md:85–91` 明确区分图内与图外授权。`server/build/upload.rs:193–237` 可以在收尾时为无签名的图外运行依赖发起查询，缺证时必须拒发平台回执。建议同步更新公共仓访问边界表和正文，说明实际引用、仅传哈希、图外禁止私有签名与上传、查询失败时的处置，并链接同版操作手册。

2. **低 · `unproven` 的说明不足以区分新增失败类型。** 工具仓 `docs/operations.md:118` 写“其中缺少可信证明的图外项计入 `unproven`”。`server/build/capture.rs:404–409` 按 `!authorized.contains(&item.path)` 累加全部图外直接失败。此次新增的 `server/build/upload.rs:197–198,217–228` 即使因为隔离而没有发起查询，或成功取得有效官方签名后发现本机内容冲突，都会走同一计数分支。`test/isolation.py:158–162`、`test/streaming.py:1169–1174` 分别验证了这两条路径。建议沿用现有计数口径，将手册明确为“补漏中直接失败的图外路径数”，按 `errors[].chain` 和 `paths` 区分原因，不能用它推断补查次数或 404 数。

3. **低 · 两个回归测试超时预算缺少取值依据。** 本机 `develop/index.md:6` 要求魔法值用文档和注释说明来源与用途。工具仓 `test/streaming.py:1112,1117` 新增 `timeout=30`、`timeout=10`，分别限制代理收尾及诊断加密、离线解密。建议复用同文件第 771–782 行的测试流程，按两个操作给预算命名并注明依据。第 1203 行已有超过五秒请求上限的说明，无需重复处理。

### 可维护性判断

以下三项是 Fowler 基线下的判断性建议。

1. **可能的 Duplicated Code。** 工具仓 `test/streaming.py:1108–1118` 的 `protected = dict(env, ...)`、`actions/private-run.sh`、`artifact open diagnostic` 和 `json.loads(opened.read_text().splitlines()[-1])["captureFailure"]` 与第 761–784 行重复。两处已分别检查不同的公开输出禁用字段。可将调用、解密和读取诊断提取为一个帮助函数，让各场景保留自己的断言。
2. **可能的 Repeated Switches。** 工具仓 `test/streaming.py:1032–1083,1107–1143,1153–1184,1215` 扩展到七个场景。同一个 `attempt` 反复决定目标选择、故障注入、执行方式和成功断言，例如 `if attempt in (3, 5, 6)`、`success=attempt in (2, 4)`。第 4 次还通过 `local-4` 和未重置的 `packages.official[info]` 影响后继场景。可用具名场景分别声明索引、官方响应、故障与期望，单独保留确需顺序的账本复用步骤。
3. **可能的 Primitive Obsession。** 工具仓 `nix/diagnostic.rs:439` 新增 `matches!(cause.stage, "evidence" | "reuse")`。这些字符串在 `nix/diagnostic.rs:104`、`server/build/upload.rs:155–168`、`server/build/capture.rs:260,266,322` 分别构造。以后更名时若漏改判断，会静默退回只保留首个样本。可在 `Cause` 中用具名构造函数集中决定哪些阶段收集逐项路径，保持现有序列化值。

其余九项基线已核对。未发现值得单列的 Mysterious Name、Feature Envy、Data Clumps、Divergent Change、Speculative Generality、Message Chains、Middle Man、Refused Bequest 或 Shotgun Surgery。公共仓 6 份工作流的 19 处 Action 固定标签与同版验收遵循 `nix-cache/docs/adr/0003-consume-verified-fork-releases.md:3–7`。工具仓 `docs/releases.md:223–227` 允许源码在真实发行资产可用前领先上次生成的清单。两者均不计问题。

合计 3 项书面规范或文档差异、3 项判断性建议。最应优先修正的是公共仓对官方查询范围及失败处置的说明。

### 处理结果

1. **公共 CI 的查询边界。** 公共仓 `121d252` 同步访问边界表与正文，区分图内第三方签名候选和收尾时实际引用的图外运行依赖。明确固定官方地址、匿名按哈希查询、图外禁止私有签名和上传、缺证或冲突拒发平台回执。两个链接均指向同版操作手册，已在工具仓本地核对目标标题。
2. **计数口径。** 工具仓 `0d9258a` 在[加密附件说明](../../../docs/operations.md#加密附件)中明确 `unproven` 统计补漏阶段直接失败的图外路径。隔离而未查询、已查到有效签名但本机内容冲突都会计入。回环测试分别核对隔离和内容冲突时的请求及失败数，未变更计数规则。
3. **等待时间与重复代码。** 工具仓 `0d9258a` 将捕获、加密交付、离线解密及读取诊断共用的步骤收进 `encrypted_capture_failure`。收尾与密封沿用代理退出的 30 秒预算，离线解密沿用小文件本地子进程的 10 秒预算。各场景继续检查公开输出与密文不得出现路径、凭据或指定错误分类。
4. **场景间依赖。** 工具仓 `0d9258a` 用具名场景指定目标、生产索引、官方响应与本机查询故障，场景结束后清理官方响应并恢复初始入口和构建环境。尝试号仅标识轮次，账本复用与冲突场景显式指定先前构造的账本。第三方签名仅写入本次测试的隔离 Store。
5. **逐项路径。** 工具仓 `0d9258a` 将取证与复用阶段的构造和逐项路径保留规则集中到 `Cause`，不改变序列化字段。实际捕获脚本交付的加密诊断解密后，两个同为 404 的依赖归为一组，两条路径均在 `paths`。账本冲突保留 `reuse` 和冲突路径。叶子补查成功但上层缺证时，同时保留补查成功项及失败项。

## Spec

静态审查了两个仓库 `integration/platform-publication` 的合并基点差异和提交记录。工具仓为 `2f52439..59cfbf3`，公共 CI 仓为 `e6daf94..e8f96ed`，两仓均无未跟踪文件。规格及决定的行号相对工具仓 `.scratch/platform-publication/`。

### 未完整覆盖

1. **P2　回退找回的已实现依赖仍可能拿不到部分回执。** `spec.md:32` 要求“已实现的依赖在目标失败后仍能参加部分发布”，第 72 行要求捕获“已实现的构建依赖”。`docs/adr/0024-capture-realised-dependencies.md:3,7` 也明确允许仅有依赖和独立探针。以唯一固定输出根按 `out=null` 登记、收尾预演能确定其路径、根构建失败但选定的固定输出依赖已实现为例。闭包查询失败时，`crates/nixcache/src/server/build/graph.rs:375–385` 本次能在回退检查中找回依赖，却用 `dynamic.retain` 同时删掉未实现根的预演路径。第 392–408 行随之生成空的 `partial.outputs`。依赖存在，收尾会继续到 `server/build/capture.rs:648–652`，最终被 `crates/nixcache/src/receipt.rs:272–292` 的 `partial.outputs.is_empty()` 拒绝。该边界在基线已存在，本次回退修复没有完整覆盖。`test/streaming.py:285–305,354–363` 将两条已实现路径都列为根，因此不会触发。建议分别保留预演路径和已实现路径。前者可用于失败报告中的选定根清单，后者决定捕获、根和授权。补一例仅依赖成功的回退测试，核对 `roots` 与 `runtime` 均为空，回执只捕获依赖与探针，未实现根不得签名或上传。

2. **P2　公共 CI 的 v14.0.2 说明遗漏了新查询范围和拒绝规则。** `spec.md:76` 限定“图外禁止私有签名或上传，缺证、隔离或内容冲突拒发整个平台的回执”，`decisions.md:29,31` 记录“允许只向官方补查哈希，查不到仍拒绝回执”。公共仓 `nix-cache/README.md:3,210` 和 `.github/workflows/build-nix-cache.yml:258` 已切到 v14.0.2，README 第 130、157 行仍只说明第三方签名候选的查询，且写“超时、查询失败或签名无效时按需私有上传”。按工具仓 `crates/nixcache/src/server/build/upload.rs:193–237`，收尾还会向官方发送缺证且无签名的图外运行依赖哈希，这类依赖补查失败时拒发回执。该差异影响使用者判断哪些哈希会发给官方以及如何排障。建议在公共仓分别说明图内和图外规则，可链接工具仓 `docs/operations.md:84–91,107–112` 的查询与加密诊断说明。

### 其他核对

- 未发现超范围行为或其他实现偏差。图外补查仅从登记图及本机引用得出，生产客户端固定官方来源、禁用代理和重定向。签名与本机完整指纹匹配后才写入回执。查询失败仍可继续补齐独立项。依据为 `crates/nixcache/src/nix/official.rs:59–98,121–165`、`server/build/upload.rs:193–237`、`server/build/capture.rs:347–442,457–459,525–588`。
- `decisions.md:31` 要求“逐项保留取证失败的路径和原因，保留实际补查成功项供同轮核对”。`crates/nixcache/src/nix/diagnostic.rs:102–116,437–460` 按组保留逐项路径和分类，`server/build/capture.rs:417–422,505–511` 保留成功补查项。`actions/private-run.sh:15–33`、`actions/capture/sample.mjs:87–96,179–195`、`actions/capture/action.yml:76–102,113–120` 将明细送入密文，未见写入公开日志或汇总的新增路径。工单 13 第 108–112 行准确说明旧运行只能找回 1 个样本，不能从新代码推断历史其余 21 项。
- 本次仅做静态审查，未执行测试或接触网络、生产、凭据及私库。工单 13 第 17–21 行中未完成的上线步骤仍须独立验收。`spec.md:138` 要求“若后续改动影响恢复流程，须对最终版本补验”。本次 `nix/official.rs:106–128` 重构了共用的恢复查询，静态对照保持了既有分流语义，建议保留最终版本的恢复回归结果。

共 2 项未完整覆盖。影响最大的是仅有依赖成功时仍可能拒发部分回执。

### 处理结果

1. **仅选定依赖已实现。** 工具仓 `9d61834` 在 `--capture-query` 中登记唯一固定输出根 `out=null`，用真实 Nix 的固定输出和离线预演复现。变更前，普通闭包查询及模拟闭包查询失败后的逐批有效性检查均拒发回执。修复后在筛选捕获集合时才排除未实现的路径，精确预演得到的根仍可作为 `partial.outputs` 的失败证据。两种模式都只捕获选定依赖和独立探针，`roots` 和 `runtime` 为空，未实现根没有路径清单。成功报告仍要求选定输出全部已实现，回执校验和私有签名授权均未放宽。
2. **公共仓说明。** 公共仓 `121d252` 已同步，见 Standards 的处理结果第 1 项。工具版本保持 `14.0.2`，发行清单未改。

### 本地验证

- 工具仓 `0d9258a` 通过改动文件的 nightly 格式检查、工作区依赖检查、工作区全目标 Clippy（警告视为错误）、原生构建和文档测试命令。三个文档测试目标均无用例。独立 GHCR 106 项，工作区 230 项，均通过且无跳过。
- 裸 Nix 2.35.6+1、独立 HOME、隔离 Store、空替代源、临时密钥和回环注册表下，`test-ghcr` 工具通过 `test/cache-e2e.py` 的 `--capture-query`、`--stream-proofs`、`--stream-pressure`、`--isolation` 和 `--rebuild`。恢复回归在移除可变元数据后重建索引并实读探针，覆盖官方证据缺失、无效签名及请求故障的处理分支。
- 公共仓仅修改文档。两个工单分支均包含各自最新集成点。上述验证均在本地完成，未访问线上或私有配置仓库。历史运行中未保留的 21 个样本仍无法还原。[工单 13](../issues/13-production-cutover.md) 的同轮双平台完整验收与设备实读仍待完成。
