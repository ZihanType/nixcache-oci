# 免费额度核对

## 日常构建

在工具仓使用配套发行版的 `actions/report`，按[构建观测与免费额度](operations.md#构建观测与免费额度)设置分析只读令牌、账户、Worker 和 D1。普通构建启用 `NIXCACHE_OBSERVE=true` 和 `measure-round: 'true'`，无需账单读取权限。代理停止、续期、冻结或恢复、验收各自生成 `nixcache-cost-*-attempt-*` 汇总附件。GC、备份和盘点在各自作业保留同类附件。每份保留 30 天。

Action 在验收后读取首次尝试和当前尝试的起点，下载同一运行所有尝试的成本汇总。公开报告展示 UTC 当日、整次运行和当前尝试，窗口均为左闭右开，截止于采集开始，按秒取整。分日视图用每个 UTC 零点切开，整次用量独立查询，不能把各次尝试、并行作业和整次报告相加。排队、重跑间隔与同时访问该资源的其他请求都可能在窗口内。有延迟或缺项时保留已知值并告警。独立统计不传 `measure-round`，未取得所请求的指标时返回非零。

独立修复工作流使用自己的运行号和尝试号。原快照修复（`repair`）、复验领取（`claim`）和灾备后手动复核（`repair-recovered`）各自将操作写到 Runner 临时目录的同名 `.private` 文件，通过同版本的 `actions/cost` 只上传匿名成本。成功构建触发的空候选查询也计入维护。按日核对时，额外下载当天这些运行的附件，不能只取原构建的附件。

## 成本来源和估算

公开成本按 UTC 日、用途、运行、尝试、平台和作业阶段汇总，记录组内最早和最晚的请求发起时间。首次提交丢失响应仍计请求，未取得 D1 结果时对应合计未知。原客户端明确重发同一发布或登记请求时单列重试。GitHub 重跑按实际尝试编号保留，沿用旧附件只计算一次。冲突的同一来源无法核对。自定义验收可用 `NIXCACHE_OPERATIONS` 指向单一阶段的私有日志，设置 `RUNNER_TEMP`、`GITHUB_RUN_ID`、`GITHUB_RUN_ATTEMPT` 和目标用途，构建还需 `NIXCACHE_SYSTEM`。执行 `node actions/report/cost.mjs build` 生成 `cost-build.json`，每一来源使用独立目录。原始日志不得上传。

|预计项|包含的实际操作|
|---|---|
|`reuse`|批量复用登记、逐项预检及补证|
|`publish`|发布批次、官方证明、发布状态和关闭授权|
|`index`|读取全量索引、变更、按项查找|
|`renewal`|统一续期|
|`verify`|冻结及核对快照|
|`maintenance`|备份、盘点、恢复、修复、复验候选查询及领取|
|`cleanup`|GC 维护和清理|
|`retry`|明确重发的请求，已从上列分项中剔除|

成本按接口归属。某次发布内部的索引维护、认证、重复登记或历史清理，都随该次请求计入 `x-nixcache-d1`，不能再追加到索引或清理分类。只计算真实的语句和 D1 返回的读写行数。未单独计量的 SQL 子步骤保留在所属接口内。估算前选取相同初始覆盖和负载下的独立基准，按业务量、索引维护、旧数据清理和预期重试分别估计，不按 HTTP 批次数推算写行。保留估算的输入和依据。

日常参考将客户端已记录的请求和 D1 成本作为预计合计，与同窗口 GraphQL 的项目指标对照。正式核对使用事前计划。绝对差取实测与预计之差的绝对值，相对差为绝对差除以预计值，预计为零或未知时不计算。项目云端减客户端为未归因差额。账户减项目只说明项目外流量。同一项目的其他客户端、统计延迟、收到请求但未返回计量、跨边界的网络传输、采样等都可能造成差额。

## 正式只读采集

1. 核对真实 Worker、数据库 UUID 和账户归属，保留私有核对记录。每次只统计一个目标。采集端与所有成本来源使用同一 `NIXCACHE_USAGE_TARGET`，可选 `production`（默认）、`benchmark`、`cold-b`、`cold-a`。公开用途仅用于分组，不会选择或更改资源。
2. 日常分析令牌仍然只授予 Account Analytics Read。另在独立的受信核对环境中准备仅含 Billing Read 的 `NIXCACHE_BILLING_TOKEN`。先用同一账户的 `cf billing usage get-account-billable-metrics` 私下查清覆盖**全部共享观测产品的摄入总量**的唯一指标，把其 ID 设为 `NIXCACHE_INGESTION_METRIC`。如果接口不可用、只有分产品数据或无法核实口径，保留未知。不要给普通构建这两项环境变量。
3. 采集使用 [cf 账单用量 v2](https://developers.cloudflare.com/api/billing/usage/methods/get-account-usage-v2/) 的 `ConsumedQuantity`。接口可能受限。只接受匹配账户、指标和完整 UTC 日的唯一用量行，含免费部分，识别字节、十进制 MB 和 GB。拒绝更正行、事件数、月度汇总或同日重复行，不使用 `PricingQuantity` 或费用。cf 在独立临时目录运行，分析令牌不传给它。外部接口没有保证所有账户都能取得共享摄入指标，不能据此填零。
4. [账户共享观测摄入](https://developers.cloudflare.com/observability/pricing/)包括 Workers Logs、Traces 等产品，按实际接收的未压缩字节核算。免费 500 MB/日，日常目标 250 MB/日。[观测限制 API](https://developers.cloudflare.com/api/observability/usage-limit/methods/get/)只提供限制和采样状态。采样事件数和日志条数不能代替用量。
5. 在自然日结束后，固定窗口进行两次采集。首次写出报告后等待 `--recheck-after` 指定的秒数再复查。以下示例等待五分钟，按实际分析和账单延迟调整。首次结果保存在 `cloudflare.initial`，复查结果保存在 `cloudflare`。两次都保留时间和来源。未启用独立账单读取时，日常统计的 `complete` 仅表示已经请求的指标齐全。

```fish
# 统计 3 月 3 日这个完整的 UTC 日，截止点不包含在内。
nixcache usage --until 2026-03-04T00:00:00Z --recheck-after 300 --output usage-report.json

# 统计整次运行、第二次尝试及两者涉及的完整自然日。显式传入真实运行编号。
nixcache usage --run-id 42 --attempt 2 --target benchmark \
    --run-since 2026-03-03T23:35:20Z --since 2026-03-03T23:57:00Z \
    --until 2026-03-04T00:07:00Z --full-days --recheck-after 300 --output run-report.json
```

`--full-days` 要求窗口经过的自然日均已结束。每个自然日独立记录项目和账户指标、D1 存储样本及账户共享摄入。整次运行和尝试分别记在 `run`、`round`，跨日时附带分段 `slices`。按附件保留期限制一次覆盖最多 30 天。窗口按 GraphQL 时间查询，项目按脚本和数据库筛选，账户不加项目筛选。D1 查询由读查询与写查询相加，读写行数另取。采样均值取 `avg.sampleInterval`，大于 1 的值仅作估计，不能二次放大。P50、P99 直接取相应窗口的统计结果，不能保证每次调用都在 10 ms 内。

## 正式判定

选择单次尝试时，只核对和它相交的完整 UTC 日，包括首次采集和复查。所选窗口跨日时，先按请求发起时间核对每个 UTC 分段的项目请求、查询、读行和写行，再核对整段总量。汇总里的正负差额即使相抵，分段差额仍会使结论为未知。分组时间与所属 UTC 日不符时，成本来源无效。

在私有目录保存计划，下面是单次构建来源的示例。正式使用时按实际作业清单逐项列出 `sources`，为全部涉及的类别填写四项预计总数。非构建作业的 `platform` 可省略，`stage` 可为 `build`、`renewal`、`freeze`、`restore`、`verify`、`gc`、`backup`、`inventory`、`repair`、`claim`、`repair-recovered`。`accountDatabases` 来自独立复核的账户库数。可选 `project` 和 `account` 补充非加性指标的预测，存储样本和共享摄入只用整日窗口比较。

```json
{
  "scope": "daily", "target": "production",
  "start": "2026-03-03T00:00:00Z", "end": "2026-03-04T00:00:00Z",
  "accountDatabases": 2,
  "sources": [{"runId": 42, "attempt": 1, "stage": "build", "platform": "aarch64-darwin"}],
  "estimates": {
    "reuse": {"requests": 5, "queries": 30, "rowsRead": 180, "rowsWritten": 5},
    "index": {"requests": 2, "queries": 8, "rowsRead": 45, "rowsWritten": 0},
    "publish": {"requests": 3, "queries": 18, "rowsRead": 28, "rowsWritten": 17}
  },
  "project": {"cpuP99Ms": 2, "storageBytes": 50000000},
  "account": {"ingestionBytes": 200000000}
}
```

```fish
# 逐次运行下载成本汇总，分别放在各自目录，其他运行也按相同方式下载。
gh run download 42 --repo owner/ci --pattern 'nixcache-cost-*-attempt-*' --dir costs/42
node actions/report/reconcile.mjs usage-report.json costs plan.json
env GITHUB_STEP_SUMMARY=usage.md node actions/report/summary.mjs render usage-report.json
```

核对程序只向本机刚采集的报告追加 `cloudflare.reconciliation`，不下载或执行构建代码。计划和原始账单不得作为公开附件。省略计划仅生成日常参考。传入计划时，窗口、目标、成本来源、复查、采样、D1 读写、CPU、账户共享摄入、存储覆盖或独立预计不全，保留结果并返回非零。分日合计和整次窗口矛盾也不能判定。项目与账户日额度独立查看，不能相加。

`scope` 可选 `daily`、`run`、`round`。普通项目按日常 50% 目标检查，冷构建必须按整次运行 `run` 检查 80% 目标。另检查账户当日用量是否超过免费上限、每日观测目标、存储样本以及可见的 CPU 超限。`within` 仅表明所列指标的核对结果，无法保证未观测库、逐次 CPU 或未来负载均合规。用量验收仍需单独核对运行清单、成功状态、部署和采样生效范围。两类恢复叠加日常负载时分别使用排除了该次恢复流量的独立基准，详见 [ADR-0036](adr/0036-benchmark-cloud-metadata-before-production.md)。

## 观测参考量

[隔离元数据基准](cloud-benchmark.md)另从管理机调用 [cf o11y usage](https://developers.cloudflare.com/api/observability/methods/usage/)。使用 `--from` 和 `--to` 的 Unix 毫秒值与 `--tz UTC`。按同一个固定窗口延迟复查，窗口跨日时分桶显示，标记是否覆盖完整自然日。核对所有 `breakdown[].count` 之和与 `events`，按 UTC 日对 `eventSize` 求和。账户口径覆盖接口返回的所有服务和数据集，项目只取与已核实 Worker 名完全匹配的记录。空服务名仅计入账户。空桶、未匹配项、分桶或合计异常不能补为零。

`eventSize` 是ABR 调整后的估计字节数，字段名中的 `Abr` 用于区分观测来源。事件数也经过调整。不能按事件数或采样率反推精确字节，不能将采集不到的共享产品或同窗其他服务分摊到本项目。这些结果仅用于观测对照，不能填入 FOCUS 的 `ConsumedQuantity` 或作为正式 250 MB/日目标判定。
