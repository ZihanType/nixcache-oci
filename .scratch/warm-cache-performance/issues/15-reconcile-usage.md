Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-27
Blocked by: 01

# 15 完善免费额度报告

付费期间也能按免费基准分别查看项目与账户的消耗。维护者可以复查同一窗口的估算偏差，明确哪些结论仍缺数据。

关联[规格](../spec.md)中的用户故事 36、37、38、39、40、41、42、48、50 和决定 Q8、Q9、Q10、Q20、Q32、Q35。

前置工单为 [01 构建耗时与成本计量](01-measure-build-cost.md)。

## 验收条件

- [x] 按 UTC 自然日、运行、尝试和目标资源报告起止时间。首次采集后延迟复查相同起止时间，保留两次结果及数据来源。跨日拆分、重试和并行阶段汇总均不得重复计算。
- [x] 逐项对照预计值、实测值、绝对差和可计算的相对差。分解复用登记、发布、索引、续期、验证、清理和重试的成本，明确无法归因的差额。不能从 HTTP 批次数推算 D1 写行数。
- [x] 分别报告 Worker 请求、CPU 分位数、D1 查询与读写、项目单库和账户整体存储及样本时间。标明免费分母和覆盖范围，不能借项目样本推算账户剩余额度，也不能凭 CPU 分位数保证每次调用都达标。
- [x] 保留 Workers Logs 100% 和 Traces 10% 初始采样配置，隐藏查询参数，不外发。核实账户共享的观测摄入量与每天 250 MB 的日常目标，不用采样记录数替代真实用量。调整采样时记录生效范围。
- [x] 模拟统计延迟、合法零值、缺项、采样、其他流量和重叠窗口。日常构建统计失败只告警，独立统计保留部分结果并报错，正式验收关键指标不全不得判定通过。公开报告不含私有明细。

## Comments

### 2026-12-27 本地验收

- 在 `warm/15` 实现采集、复查和部署回读（`2b378e5`），合入截至 `a9af6ca` 的集成结果（`1fda7e7`），贯通成本附件、私有计划、额度判定和使用手册（`1e27f1c`）。入口与复核条件见[免费额度核对](../../../docs/usage.md)。
- `/run/current-system/sw/bin/python3 test/test-workspace-deps.py`、`cargo build --locked -p nixcache`、`cargo nextest run --locked -p nixcache-ghcr`（92 项）、`cargo nextest run --locked --workspace`（197 项）通过。工作区和启用 test-ghcr 的 nixcache 均通过 `cargo clippy --locked` 的全部目标检查，使用 `-D warnings`。改动的 Rust 文件通过 rustfmt 检查。
- `cargo build --locked -p nixcache --features test-ghcr` 后复制独立二进制，设置 `TMPDIR=/private/tmp/mem` 和 `NIXCACHE_BIN` 运行 `bash test/test-e2e.sh`，46 项通过。补强核对后复跑 `node --test --test-name-pattern='收尾补齐已知' test/streaming.mjs` 和 `node test/worker-preflight.mjs` 通过。另跑 `node --test test/*.test.mjs`（82 项）和 `node --test test/usage.mjs`（24 项）均通过。
- 真实本地 Nix、临时签名、Rust Worker、D1 与回环 GHCR 的一次三轮样本中，按 Worker 请求、查询、读行、写行排列，冷轮为 20 / 229 / 1116 / 426，暖轮为 10 / 56 / 253 / 22，增量为 10 / 60 / 297 / 40。客户端汇总与网关及 D1 计量相符。同一暖样本的 25 项登记逐条为 25 / 150 / 225 / 25，合批为 5 / 30 / 180 / 5。实际重试和响应丢失另有用例。
- 模拟同窗的项目 7 次、账户 2000 次请求，复用登记预计写 8 行、实测 10 行，绝对差 2 行、相对差 25%。账户共享摄入 0.25 GB 恰为目标，0.26 GB 超标。验证首次延迟缺项后同窗复查、零值、跨日矛盾、并行与重跑去重、冲突来源、采样、私有字段过滤、统计失败分级。错误窗口、数据缺失或无法归因均未获正式通过。
- 未推送、部署或读取真实账户账单。部署回读和云端响应以模拟验证。保留 Logs 100%、Traces 10%、持久化、隐藏查询参数及无外发配置。[FOCUS v2](https://developers.cloudflare.com/api/billing/usage/methods/get-account-usage-v2/) 包含套餐内用量，但公开说明不能确认具体账户是否提供按日共享摄入字节。18、21 须独立核实账户、指标与生效范围。未核实、按月、事件数、计费净额、重复或更正行均不代替总摄入量，缺项保留未知。本工单通过的是本地报告能力验收，真实额度结论留给后续工单。

2026-12-27，工单 01–16 联合评审复测。修复与领取分别上传匿名成本，按 UTC 分段核对差额，重跑只核对涉及的自然日。用量 25 项测试通过，含日额度边界与超一单位。见[规格问题与复现](../reviews/01-16-spec.md)及[两仓验证记录](../reviews/01-16-standards.md#两仓验证记录)。
