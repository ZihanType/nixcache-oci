Status: ready-for-agent
Blocked by: 12

# 13 核实双平台完整验收和个人代理切换

前置工单 [12](12-release.md) 已结案。此处记录首次切换的证据与缺口。原生产包的操作授权已经用完，禁止再次清空。这里的运行记录不授权重建、访问个人凭据、切换生产服务或变更套餐。

## 验收条件

- [x] 原包处置和新私有包初始化完成。已核对私有性、拒绝匿名读取和 CI 权限。一次性迁移、清理及专用演练入口已撤除。
- [x] 首次冷构建失败后，保留受控清单和正文，完成生产索引重建和探针核验。
- [x] [公共运行 52334209448 第 1 次尝试](https://github.com/ZihanType/public-nix-ci/actions/runs/52334209448/attempts/1)在提交 `37e32e2` 上完成两平台构建、统一发布和[全平台完整验收](https://github.com/ZihanType/public-nix-ci/blob/37e32e2a3977f7efa55c1379c53b2970a8cfddcb/nix-cache/README.md)。本条只证明云端结果。
- [ ] 核对同一尝试的目标范围、索引摘要和两个探针的本机实读证据。要求个人只读代理固定原快照，经 `/private` 从独立空缓存下载并验签，核对来源与内容。SSH 下无法静默取凭据时暂停。恢复探针、历史代理、附件或云端验证不能替代此项。
- [ ] 核实个人常驻代理切换后的实际读取、三仓版本与配置，以及私有派发、四小时预热和每日维护的实际状态。
- [ ] 核实生产 CI 与个人代理均已脱离 Cloudflare、旧 Worker 服务已停止且云资源保留。缺少证据时保持开放。性能和套餐另见 [14](14-measure-seven.md)、[15](15-observe-and-cancel.md)。

## Comments

### 故障与修复依据

1. [首次冷构建](https://github.com/ZihanType/public-nix-ci/actions/runs/52291104514/attempts/1)耗时 6,212 秒。两平台构建成功但没有有效回执，未发布。Linux 有 133 项直接失败，统计无法证明都是缺少官方签名，macOS 首因未留存。
2. [生产重建](https://github.com/ZihanType/public-nix-ci/actions/runs/52308439402)的命令耗时 107 秒。枚举 1,933 版本、1,683 份归档，签名和归档未报无效或冲突。1,930 条路径中有 18 个依赖缺口、46 条隔离，1,884 条可读，恢复探针通过。保留了初始空索引，与[独立恢复](11-rehearse-migration.md#独立恢复)分别计证。
3. [重建后的失败](https://github.com/ZihanType/public-nix-ci/actions/runs/52308988385)促成收尾补查和加密逐项诊断。[补查运行](https://github.com/ZihanType/public-nix-ci/actions/runs/52320594686/attempts/1)仍在收尾失败。Linux 补查成功 25 项、404 三项，macOS 成功 9 项、404 一项。四个缺口都属于登记派生的其他输出，历史记录不能证明本轮授权。
4. [归属规则](../../../docs/adr/0006-verify-official-substitutes.md#收尾核实同一派生的其他输出)修复后，回环回归分别注入后台拒绝和私有内容冲突。独立依赖可补漏，被拒路径及其引用方仍受阻，平台不出回执，生产入口不变。随后同轮云端验收通过，个人设备的完成状态须另行核实。
