## Standards

审查了 `/tmp/mem/ncw-18` 中 `git diff --merge-base 2fe7a5d` 的 28 个文件。`git log 2fe7a5d..HEAD --oneline` 共九个提交，头部为 `26edb73`，初读时工作树干净，`git ls-files --others --exclude-standard` 无输出。以这九个提交为准，未计入审查期间另行编辑的文件。依据根目录 `AGENTS.md`、`docs/agents/`、`GLOSSARY.md`、相关 ADR、基准与计量说明，以及通用开发与 Rust 规则。未发现其他 CONTRIBUTING 或 CODING_STANDARDS 文件。仅检查源码和合成数据，不涉及云端实测结果或资源清理状态。

### 书面规范问题（5 项）

1. **云端报告损坏验收快照原始密文。** `test/benchmark-job.mjs:78–82` 把 `'snapshot.enc'` 和其他文件一起用 `readFileSync(file, 'utf8')` 读取。`crates/nixcache/src/artifact.rs:169–183,294–295` 写出的是包含随机字节的二进制附件。无效 UTF-8 会被替换，外层报告能解密也无法还原快照。以含 `ff 80` 的合成字节经现有 `seal/open` 往返，UTF-8 版本逐字节比较失败，Base64 版本通过。违反 `docs/cloud-benchmark.md:87` 保留原始密文的规定，也会影响 `docs/adr/0030-freeze-verification-per-build.md:5,13` 要求的原快照复验。应独立按二进制读取并用明确命名的 Base64 字段保存，加一次逐字节往返测试。此问题出在归档阶段，不改变此前已测的验收耗时。
2. **暖轮未保留实际使用的种子尝试。** `test/benchmark-job.mjs:35–42,53` 只核对 `sample.seed && sample.run === seed && sample.paths === Number(size)`，结果只存运行号。`test/benchmark-summary.mjs:37–40,107–114` 采用 `prior.ref.startsWith(row.seed + '-')` 关联起点。同一次运行有多个尝试时，任一较早的成功尝试都能让检查通过，即使实际下载的种子尝试缺席。配对只比较最终业务输入和回执，不能证明实际使用的起点已核对。`GLOSSARY.md` 的“构建轮次”和 `docs/adr/0036-benchmark-cloud-metadata-before-production.md:16–18` 要求按真实运行及尝试区分轮次、按初始缓存状态匹配。应从解密的种子记录保留运行号、尝试号及业务证据摘要，精确关联同版成功起点，并覆盖同一运行多次尝试的反例。
3. **本机沿用旧样本时未锁定全部运行适配器。** `test/run-benchmark.py:101–110,147–161` 的 `"adapters"` 省略了 `test/metadata-fixture.mjs` 和 `test/streaming.py`。前者决定临时 D1 恢复与迁移，后者决定计时内代理的启动和退出，分别由 `test/benchmark.mjs:10,36` 和 `test/benchmark.py:12,108` 直接调用。只修改这两者时仍可沿用原测量，违反 `docs/local-benchmark.md:44–45` 对沿用时计量适配器一致的要求。应将两者纳入指纹，并用单项改变时拒绝沿用的用例验证。
4. **项目与客户端差额丢失方向，且比较窗口不完全一致。** `test/benchmark-summary.mjs:54–55,68,84–90` 用原始毫秒边界筛客户端事件，却与 `test/benchmark-measure.mjs:80–81` 向外对齐整秒的云端统计比较。`discrepancy:compare(measured,last.project)` 又走 `test/benchmark-cloud.mjs:107–113` 的 `Math.abs(observed - expected)`。实测合成客户端 12 次、云端 10 次或 14 次，两者都返回绝对差 2。`docs/usage.md:28` 规定同窗口比较，未归因差额按项目云端减客户端，事前预计误差另算。应保留原始计时，另按同一秒级窗口统计核对值，输出带符号差额，缺值保留未知。
5. **多处运行上限缺少取值依据。** 通用 `develop/index.md:6` 要求魔法值用文档和注释说明来源及用途。`test/cache-e2e.py:259,271` 的 `request_queue_size = 256`、`timeout=6000`，`test/benchmark.py:51,108,121,125,189` 的 600 秒及 60 秒，`test/benchmark-job.mjs:65,73` 的 16 MiB 缓冲和 `slice(-8192)`，`test/benchmark-measure.mjs:17,35,55,59,95–99` 的 64 MiB、30 秒、50 和 100 条上限，以及 `test/benchmark-sample.yml.in:12` 的 60 分钟均缺取值依据。部分已有用途说明。建议按请求类别给常量命名，注明实测或服务约束、超限与截断处理，并把会影响样本完整性的限制写入对应基准说明。

### 代码异味（8 项，均为判断性建议）

1. **可能的 Mysterious Name。** `crates/nixcache/src/server/build/capture.rs:182–206,223–242` 的 `let missing: HashSet<_> = report.fallback.iter().collect()` 和 `uploads.push_back(id)` 容易把补漏等同于归档缺失和必定上传。先前失败、证据失效等也会进入此队列。建议沿用术语表称作 `fallback_hashes` 和 `fallback_queue`，同时改正“只按索引区分”的注释。
2. **可能的 Duplicated Code。** `test/benchmark.mjs:42–50` 与 `test/benchmark-job.mjs:43–52` 都实现 `if (req.method === 'GET') return res.end(...)`、收集请求体、核对密文标记和返回 201。可将回执回环服务移到两者已共用的 `test/metadata-fixture.mjs`，避免校验分歧。
3. **可能的 Data Clumps。** `test/cache-e2e.py:285` 和 `test/benchmark.py:19,29–33,171–175` 把 `blobs, tags, manifests, ids` 逐个传入，再按同一组键恢复和保存。可由模拟注册表对象集中管理读写及快照转换。
4. **可能的 Primitive Obsession / Repeated Switches。** `test/run-benchmark.py:197,283` 用 `change == 100` 表示建立起点，`test/benchmark_report.py:114,198` 也按变化率判断尝试或签名检查。云端约定种子变化率为 0，且样本已有 `seed` 字段。建议按显式种子状态分支，变化率只描述路径变化。
5. **可能的 Divergent Change。** `test/benchmark-cloud.mjs:10–132` 同时定义 `observation`、`jobIdentity`、`seal/open`、`business` 和 `workflow`，分别受观测格式、运行身份、附件编码、配对和工作流模板影响。可先分出纯计量与配对函数，减小 Runner 依赖范围。
6. **可能的 Message Chains。** `test/benchmark-summary.mjs:56–68` 直接使用 `last.events.events.events.filter(...)`、`event.$workers.scriptVersion.id` 和 `groups[0].aggregates`。报告层依赖遥测返回结构和数组次序。可在采集边界解析并校验，保留原件，汇总只使用规范化结果。当前只遍历云端路由，客户端有记录但云端分组缺失时亦宜保留该路由并标未知。
7. **可能的 Shotgun Surgery。** `test/benchmark-deploy.mjs:17–31,163–173` 与 `test/benchmark-measure.mjs:13–21,65,84–94` 分别装配受限环境、身份及版本检查，且都直接依赖 `cf/dist/raw-fetch-1dbac3fb.mjs`。升级 cf 或修改身份检查要同时审查多处。建议只共用管理端只读访问与身份核验代码，保留部署、删除权限的独立边界。
8. **可能的 Duplicated Code。** `test/benchmark-measure.mjs:80–81` 和 `test/benchmark-summary.mjs:54–55` 重复 `Math.floor(... / 1000) * 1000` 与 `Math.ceil(... / 1000) * 1000`。可以共享生成左闭右开整秒窗口的纯函数，补充跨秒及末端恰好整秒的测试。

共 5 项书面规范问题、8 项判断性建议。首要问题是云端报告以 UTF-8 读取二进制验收快照，导致原始密文无法完整保留。

## 修正复核

以上保留初审的提交、位置和复现依据。修正分支从工单 17 的 `ba52e57` 快进至 `6180c8e` 后，按现行代码重新核实。五项明文问题在初审版本均成立。前两项分别与[规格复核](17-18-spec.md)第 3、2 项重合。原始附件、签名材料和遥测明细均未纳入本报告。

|编号|修正位置和结论|验证及本地提交|
|---|---|---|
|S1|由 `benchmark-job.mjs` 读取二进制，`snapshotEvidence` 保留 Base64 与 SHA-256，`benchmark-summary.mjs` 回读校验。|保留 `08d7c7c`，非 UTF-8 原件加密往返逐字节一致。|
|S2|`resume` 核对来源和真实尝试，恢复累积归档。汇总核对每次前序身份、原始种子回执、先后窗口和新增数。|错轮、错尝试和冒充空库起点的合成附件拒绝通过。见 `08d7c7c`、`7185145`。|
|S3|`run-benchmark.py` 将 D1、回环网关和计时内代理适配器全部纳入指纹。|真实样本改动 `metadata-fixture.mjs` 后原先仍能沿用。`00be67f` 后同条件可沿用，单改该文件或 `streaming.py` 均拒绝。|
|S4|`benchmark-metrics.mjs` 统一左闭右开整秒窗口，`discrepancy` 保留正负，`difference` 保留计划误差。|合成读数由只计到 1 次改为同窗 3 次，差额分别验证 −2、+2、−6 与未知。见 `7dd983a`。|
|S5|`benchmark-{control,metrics,measure,cpu,job}.mjs`、样本模板及两份 Python 入口标明运行上限及取值依据。两份基准文档列明满页、超时及诊断截断处理。|满页路由原先被判为完整，现列参考。模板渲染和 actionlint 通过。见 `4674c82`、`c9e0584`。|

### 八项设计建议

|编号|处理与验证|本地提交|
|---|---|---|
|J1|`capture.rs` 明确使用 `fallback_hashes` 与 `fallback_queue`，说明失败和失效路径也需补漏。Rustfmt 通过，原生发行模式测试客户端重编译后与修改前逐字节一致。|`c987b4f`|
|J2|两端共用 `metadata-fixture.mjs` 的 `receiptService`，统一加密标记、明文排除与交付响应。实测双版构建、回执和轻量验收。|`076e54c`|
|J3|`Packages` 负责模拟注册表的保存与恢复，保留原有归档、标签、清单、版本映射和二进制编码。起点及暖轮实测跨进程恢复。|`eada83b`|
|J4|调度显式传入起点状态，汇总按角色核对签名与尝试。起点变化率从 100 改为 0，100 条业务路径仍首次上传 101 份含探针。|`eada83b`|
|J5|管理机将计量与同窗配对独立到 `benchmark-metrics.mjs`，Runner 仍只需原来两份基准脚本和回环适配器。计量与工作流模板测试通过。|`7dd983a`|
|J6|`counts`、`fetchEvents` 和 `telemetry` 统一解析原件，按别名核对分组、合并两端路由。分组乱序时原来把 CPU 最大值 8 误作请求数，现保留 1 次及另一侧未知值。|`7dd983a`、`4674c82`|
|J7|`benchmark-control.mjs` 共用受限环境、只读 API、账户与唯一版本检查。写部署和删除仍限于部署入口。合成测试覆盖登录无效、账户不唯一、版本错配与空版本。|`4674c82`|
|J8|采集与复查共用 `windowFor`，保留真实毫秒阶段边界。跨秒及末端恰好整秒均有回归。|`7dd983a`|

### 本地回归记录

2026-12-27，独立分支修正至 `6c8b085`，`18e909f` 合入最新集成 `05c99a1`。合入只增加工单 18 验收记录。通过 `git diff --exit-code 6c8b085 -- ':(exclude).scratch'` 核实受测源码、脚本和依赖均未变化。再次运行六对样本汇总、适配器沿用正反例、Node 全部测试、Rustfmt、Ruff 和 ShellCheck 均通过。

- Rust nightly 使用仓库原目标目录。`python3 test/test-workspace-deps.py`、`cargo build --locked -p nixcache`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --locked --workspace --doc` 通过。以 `cargo nextest run --locked` 执行工作区 197 项及单独 `-p nixcache-ghcr` 92 项，另以 `nixcache_loom` 配置运行 `token_loom` 7 项，全部通过。对改动的 `capture.rs` 运行 `rustfmt --edition 2024 --check` 通过。
- 两版独立工作目录各执行 `worker-build --release . -- --locked -Zbuild-std=std,panic_abort`、`cf build` 及 `cargo build --locked --release -p nixcache --features test-ghcr`，即时复制原生程序。原生 Nix 位于测试 PATH 首位。`node test/worker-preflight.mjs` 1 项、`node --test test/*.test.mjs` 112 项、`bash test/test-e2e.sh` 55 项全部通过。Node 中含 29 项基准测试。
- `ruff check` 检查 `benchmark.py`、`run-benchmark.py` 和 `benchmark_report.py`，ShellCheck 检查主入口和 `test-benchmark-replay.sh`。三类工作流模板渲染后 actionlint 均通过。未向远端推送，也未由修正分支执行云端操作。
