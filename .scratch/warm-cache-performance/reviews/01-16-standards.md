## Standards

本地审查 `integration/warm-cache-performance` 工单 01–16。工具仓指 `nixcache-oci`（`19d80ea..da62c5d`），公共仓指 `public-nix-ci`（`80dea0f..c84c3f3`）。分别以 `git diff --merge-base <base>` 取改动，以 `git ls-files --others --exclude-standard` 查未跟踪文件，均为空列表。已核对两仓提交清单、AGENTS.md、docs/agents、相关术语与 ADR，以及本机开发、Rust 规范。以下行号均指对应 HEAD。相同原因统一编号，列出相关位置。略去工具已能强制执行的规则。

### 有明文依据的偏差（4 项）

#### S1 · 高 · 隔离后新确证正文缺失，后续构建仍无法补传

- **依据**　工具仓 `docs/adr/0035-isolate-and-repair-missing-archives.md:15–17` 规定正文缺失时允许后续获授权的 CI 核实完整产物后补传。
- **位置与证据**　工具仓 `crates/nixcache/src/snapshot/repair.rs:168–193` 先执行 `repair(report(Isolate { … }))` 再 `restore_manifest(…)`，后者失败后保留隔离。`crates/nixcache-worker/src/repair.rs:145–156` 的插入用 `ON CONFLICT(digest) DO NOTHING RETURNING digest` 丢弃后续确证。`crates/nixcache-worker/migrations/0017_archive_restore.sql:5–7` 的 `CASE WHEN f.blob_missing THEN` 决定是否返回原归档。`crates/nixcache/src/publish.rs:228–230` 缺少该归档时返回 `Publication::Pending(None)`。
- **重现**　先确证只缺清单，隔离后补建中断。原快照仍有效时，正文也丢失并通过复核。使用 SQLite 3.54.1 内存库执行全部迁移和 Worker 原插入语句，固定同一归档和快照，依次传入缺失标记 `(0,1)` 和 `(1,1)`，第二次返回零行，库内仍为 `(0,1)`，预检视图给出 `archive: null`。这验证了 SQL 状态转移，未模拟线上 GHCR 或整个 OIDC 流程。
- **建议**　在同一条语句内核对现行条目、归档身份、故障来源和有效冻结记录后，允许把新确认的正文缺失合并到已有故障。相同报告仍须幂等，保留原账本和隔离依据。增加先缺清单、补建中断、再缺正文、受信构建补传的回归案例。

#### S2 · 高 · 日常预热会产生未计量的修复查询

- **依据**　工具仓 `docs/usage.md:11–24,75` 把修复归入 `maintenance`，正式核对要求成本来源完整。`docs/adr/0034-reuse-verified-results-during-capture.md:25–27` 要求按实际请求与 D1 用量核对每日预热及维护。`docs/adr/0036-benchmark-cloud-metadata-before-production.md` 的“免费额度验收”规定关键指标不全时暂不判定通过。
- **位置与证据**　公共仓 `.github/workflows/repair-nix-cache.yml:74–84,87–119` 的修复与领取步骤均未设置 `NIXCACHE_OPERATIONS`，也无成本附件。开启对应运行模式后，构建成功也会触发领取。`nix-cache/reverify.mjs:72` 无候选时仍先调用 `invoke('nixcache',['snapshot','retries'])`。工具仓 `crates/nixcache/src/metadata.rs:176–177` 发出 `Route::Retries`，`crates/nixcache-ghcr/src/operations.rs:29,61–63` 在没有日志路径时直接发送请求。即便仅补环境变量，`actions/report/cost.mjs:13,20,28` 的 `maintenance:['backup','inventory','recover','repair']` 也缺少 `retries`，阶段白名单不接受修复和领取。
- **影响与建议**　正常成功的预热也可能每天产生多笔差额。`actions/report/reconcile.mjs:115,164–172` 拒绝未知分组，非零差额触发 `problems.add('unattributed')`。若其余数据齐全且未超限，正式核对也会落到 `unknown`。为两个作业分别接入私有日志、阶段与匿名汇总附件，将 `/v1/retries` 归入维护。测试覆盖构建成功、候选列表为空且仍发出一次查询的情形，保留原有未知判定。

#### S3 · 中 · 公共仓直接解析工具的私有准备快照

- **依据**　公共仓 `nix-cache/docs/adr/0008-consume-cache-operations-and-actions.md:3` 将通用缓存操作和 GitHub 集成交给工具仓，明确公共工作流无需跟踪缓存内部格式。
- **位置与证据**　公共仓 `nix-cache/reuse-evidence.mjs:34–46` 新增 `JSON.parse(readFileSync(join(session,'preparation.json')))` 和 `if (Array.isArray(snapshot.before)) before = snapshot.before`。文件名和字段来自工具仓 `crates/nixcache/src/server/build.rs:163–170,209–218` 内部的 `struct Preparation<'a>`。格式变化后此处静默略过，工具仓 `actions/capture/sample.mjs:45,71,101–113` 会把来源判为缺失，影响本地复用和复制统计。
- **建议**　让工具仓的捕获 Action 读取同一会话基线并在来源分类前合并。它已在 `actions/capture/sample.mjs:93–99` 读取该文件。公共仓只传 Nix 复制事件、时间和状态，继续保留无会话模式下的独立遍历及缺失时的未知语义。

#### S4 · 低 · 条件导入与无条件导入之间缺空行

- **依据**　工具仓 `AGENTS.md:18` 要求同条件导入集中，与不同条件或无条件导入之间显式留空行。
- **位置与证据**　工具仓 `crates/nixcache/src/nix/exporter.rs:25–27` 新增以下前两行，紧接无条件导入。
  ```rust
  #[cfg(feature = "test-ghcr")]
  use crate::env::Env;
  use crate::{
  ```
- **建议**　在 `use crate::env::Env;` 后加一个空行。

### 设计判断（9 项，均非硬性违规）

1. **J1 · Duplicated Code，成本导出与上传步骤散落七处。** 工具仓 `actions/{backup/action.yml:44–58,finish/action.yml:111–125,freeze/action.yml:92–106,gc/action.yml:156–170,proxy/action.yml:75–89,report/action.yml:160–174,verify/action.yml:71–85}` 重复 `run: node "$GITHUB_ACTION_PATH/../report/cost.mjs" "backup"` 对应的阶段变体、`if: always() && steps.cost.outcome == 'success'`、附件名和保留策略。增加阶段容易漏接，S2 就是实际例子。可在工具仓用共享模板生成这些步骤，或提供能按同一发行版引用的通用 Action，保留各作业原有条件及故障时只告警的处理。

2. **J2 · Duplicated Code，D1 计量头在协议两端各有一套定义。** 工具仓 `crates/nixcache-worker/src/meter.rs:10–15,56–62` 和 `crates/nixcache-ghcr/src/operations.rs:18–23,94–97` 各定义 `struct Cost { queries: u64, read: u64, written: u64 }` 与 `"x-nixcache-d1"`。字段偏差会让客户端 `from_slice::<Cost>(…).ok()` 无声降为未知。沿用工具仓 `docs/adr/0031-deliver-rust-worker-with-cf.md:3` 的共享类型方向，将头名常量和可序列化的数据结构放入 `nixcache-core`，计数器仍留在 Worker。

3. **J3 · Shotgun Surgery，免费额度变更要同步修改多处判断与展示。** 工具仓 `crates/nixcache/src/usage.rs:21–27` 有 `const REQUESTS: u64 = 100_000`，`actions/report/reconcile.mjs:67–93` 再定义 `row.requests>100_000*fraction` 等判断，`actions/report/format.mjs:76` 和 `crates/nixcache/src/report/dashboard.html:85` 还各写一次“100000 请求、5000000 读行”。可用版本化、受信的额度表统一生成判断与展示常量，至少增加一组跨端边界测试，覆盖恰好达到额度和超一单位的情况。

4. **J4 · Duplicated Code，数值有效性和时长规则重复。** 工具仓 `actions/report/performance.mjs:4–6` 导出 `duration = (a,b) => valid(a) && valid(b) && a <= b ? b-a : null`，`actions/capture/sample.mjs:5,9–10,119–130` 已导入同模块却继续使用同义的 `elapsed`，`actions/report/reconcile.mjs:9` 又定义 `Number.isSafeInteger(n)&&n>=0`。共享非负整数检查和既有 `duration`，保留不同指标对未知值的展示规则。

5. **J5 · Duplicated Code，原运行与附件的资格判断分别用 jq 和 JavaScript 实现。** 公共仓 `.github/workflows/repair-nix-cache.yml:44–63` 写有 `.path == ".github/workflows/build-nix-cache.yml" and .head_branch == "main"` 以及来源、附件身份校验，`nix-cache/reverify.mjs:23–46` 重复 `origin.path !== '.github/workflows/build-nix-cache.yml' || origin.head_branch !== 'main'` 和对应附件规则。两阶段独立复查是必要的。可按公共仓根 `docs/adr/0008-organize-ci-features-by-context.md:3` 的薄入口原则，在固定受信版本的功能目录共享纯校验逻辑，或用同一批正反测试样例约束两套实现。保留事件与当前 API 的独立取证、权限分离和不同阶段的附加要求。

6. **J6 · Message Chains，逐故障沿快照内部集合查找原始条目。** 工具仓 `crates/nixcache/src/snapshot/repair.rs:107–119` 在每个故障中执行 `snapshot.submissions.iter().flat_map(|s| s.capture.private.values()).find(…)`。若大量归档同时丢失，最坏要扫描故障数乘以全部路径数。可借助 `crates/nixcache/src/snapshot.rs:196–213` 已按摘要汇总的步骤保留代表条目的位置，或只在修复时一次建立所需摘要的查找表。保留跨平台大小与清单一致性检查。

7. **J7 · Primitive Obsession，读写操作由布尔参数切换。** 工具仓 `crates/nixcache-worker/src/lib.rs:223,228` 使用 `publication::renew(&env, request, route == Route::Registered)` 和 `publication::close(&env, identity, route == Route::Cancel)`。`crates/nixcache-worker/src/publication.rs:436–489` 用 `check: bool` 区分只读预检与更新续期，两个分支又从 `args[0]` 到 `args[3]` 各取不同参数。可显式区分登记核查与续期入口，公用请求校验，关闭与取消则用有名称的操作类型表示。这样调用处可直接看出是否写账本。

8. **J8 · Data Clumps，允许补传的原归档和故障版本依赖调用者配对。** 工具仓 `crates/nixcache-core/src/metadata.rs:300–304` 暴露 `archive: Option<Private>` 和 `version: Option<u64>`，`crates/nixcache/src/publish.rs:228–238` 将它们拆装为 `Preflight::Missing(archive, proof.version.ok_or(Integrity)?)`，`crates/nixcache/src/publish/restore.rs:25–29` 又接收 `original: &Private, version: u64`。可在预检验证后将二者封装为同一个已确认补传依据，单独表示仅因依赖而隔离、尚不能补传的分支。传输格式无需随之改变。

9. **J9 · Feature Envy，生产视图负责组装索引条目的指纹。** 工具仓 `crates/nixcache/src/server/live.rs:79–88` 的 `LiveIndex::matches` 不访问视图自身，直接取 `fingerprint(&meta.store_path, &meta.nar_hash, entry.nar_size, &meta.references)`。可把提取用于内容指纹的字段收回到 `IndexEntry` 的方法或核心库的同一辅助函数，视图只负责挑选已验签的条目并比较指纹。保持“指纹相同”和“已验签”两个结论各自独立。

## 处理结论（2026-12-27）

明文偏差 4 项均成立，高 2 项、中 1 项、低 1 项。最严重的 S1 会阻断确证正文缺失后的合法补传，S2 会让正常预热留下未归因的维护流量。S1 和 S2 与[规格报告](01-16-spec.md)第 3、6 项重合。两轴去重共 11 项缺陷，设计建议另计 9 项，均已采用。下表仅在公共仓的提交前标明仓库。

|编号|处理及验证|本地提交|
|---|---|---|
|S1|重新核实现行条目、账本、同源快照后才允许升级正文缺失。连续故障、幂等和受信构建补传通过。|`95f1ef0`|
|S2|把新的修复、领取和灾备复核作业分别计量，重试候选查询也归维护。真实客户端在空候选时实测一次请求，D1 成本非零。|`7cddcda`、公共 `57af879`|
|S3|公共仓不再解析私有准备文件。工具仓从会话取基线，保留无会话独立采集。删去调用方传入的基线后，暖轮本地复用计数原先失败，现通过。|`9ab6985`、公共 `791cc86`|
|S4|测试专用导入移到相同条件的代码块中，和无条件导入分离。两种特性均通过编译及 Clippy。|`deb00c6`|
|J1|共享模板生成成本汇总、上传和保留策略，保留作业条件，CI 用 `node actions/report/cost-steps.mjs --check` 防漂移。新入口 `actions/cost` 也使用同一模板。|`7cddcda`|
|J2|协议双方引用核心库的 D1 头名和成本类型。回环 Worker 用量测试覆盖真实的编码与解码。|`cd1775b`|
|J3|采用跨端边界测试，三种日用量在项目恰好 50%、账户恰好 100% 时核对通过，任一项多一单位均判超额，同时校验原生百分比、摘要与 HTML 展示分母。额度常量仍在各语言本地，变更时由测试约束。|`1f5b99a`|
|J4|计量、样本和对账共用非负安全整数及用时校验，未知值仍区分展示。|`9ab6985`、`1f5b99a`|
|J5|保留事件和 API 两次独立取证，使用同一批无效来源及附件用例。事件与附件同时给出不合法但相同的提交号时，旧 jq 会接受，现已拒绝。|公共 `57af879`|
|J6|仅遍历一次快照，按故障摘要建立代表条目表，保留跨平台一致性核对。混合故障的只读复查通过。|`15806b9`|
|J7|分开登记核查与续期入口，共用携带路径校验，关闭、取消显式命名。原生回环的重跑续期和发布关闭通过。|`46305f0`|
|J8|预检后用同一个归档凭据传递原归档与故障版本。仅受依赖牵连的分支仍不能补传。原有预检传输字段不变。|`68a7b51`、`deb00c6`|
|J9|将内容指纹组装收回索引条目。核心库保留独立验签，视图只比较通过验证的指纹。|`cd1775b`|

## 两仓验证记录

- 工具仓从 `da62c5d` 到 `1f5b99a`，公共仓从 `c84c3f3` 到 `57af879`。两边在各自 `warm/review16` 执行 `git merge --no-edit integration/warm-cache-performance` 均已是最新。两仓 `git diff --check` 通过。
- 使用系统 Nix 的原生可执行文件，独立临时目录下运行。以 `worker-build --release . -- --locked -Zbuild-std=std,panic_abort` 和本地 `cf build` 编译本工作树 Worker。以 `cargo build --locked -p nixcache --features test-ghcr` 构建测试工具并复制到独立路径供 `NIXCACHE_BIN` 使用。`node test/worker-preflight.mjs` 通过 1 项，包含重复应用迁移。`bash test/test-e2e.sh` 的私有包检查和全部 54 项测试通过，含 25 项用量测试。使用独立 Store、临时签名、本地 D1 和回环服务。
- `python3 test/test-workspace-deps.py`、`cargo build --locked -p nixcache`、`cargo clippy --locked --workspace --all-targets -- -D warnings` 及 `cargo clippy --locked -p nixcache --features test-ghcr --all-targets -- -D warnings` 通过。`cargo nextest run --locked -p nixcache-ghcr` 单独通过 92 项，`cargo nextest run --locked --workspace` 通过 197 项。本机个人 rustfmt 配置重排了未修改文件中的条件导入，显式用空配置文件执行 `cargo fmt --check -- --config-path <空的 rustfmt.toml>` 按默认规则通过。
- `node --test test/*.test.mjs` 通过 83 项，公共仓 `node --test nix-cache/tests/*.test.mjs` 通过 68 项。工具仓 CI 的 ShellCheck 命令和成本模板检查通过。工具仓工作流与公共仓缓存工作流均通过 actionlint，仅忽略本机版本不识别的既有 `concurrency.queue`。
- 未执行真实云端操作、推送、GitHub 托管作业或切换发行版。附件止于本机上传输入，线上验证和配套版本切换仍归后续工单。
