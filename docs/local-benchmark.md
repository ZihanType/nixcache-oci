# 本机暖构建对照

这组基准用于在切换前比较 v12.0.1 和当前工作树的原生客户端及配套 Rust Worker。使用本机 Nix、真实签名和临时 D1。GitHub 身份签发、GHCR、Packages、官方缓存查询和回执交付均在回环地址运行。无需云端凭据。

## 准备

按 [Worker 本地验证](../crates/nixcache-worker/README.md#验证本地读取)准备构建工具。另外需要 Git、jq、Python 3.9 以上和可执行本地构建的 Nix。以下 fish 命令从候选版根目录运行。若本机包装了 Nix，先将原生 Nix 所在目录放在 PATH 首位。临时目录须能作为独立 Store 的根目录，macOS 上使用真实路径。

```fish
set candidate "$PWD"
set work (realpath (mktemp -d))
set -gx TMPDIR (dirname "$work")
git worktree add --detach "$work/v12" v12.0.1
for name in v12 candidate
    if test "$name" = v12
        cd "$work/v12"
    else
        cd "$candidate"
    end
    set target (cargo metadata --locked --no-deps --format-version=1 | jq -r .target_directory)
    time cargo build --locked --release -p nixcache --features test-ghcr
    and cp "$target/release/nixcache" "$work/$name-bin"
    and cd crates/nixcache-worker
    and npm ci
    and time env CC_wasm32_unknown_unknown=clang AR_wasm32_unknown_unknown=llvm-ar npm run build
    or break
end
cd "$candidate"
set -gx NIXCACHE_BIN "$work/candidate-bin"
```

两个版本共用 Cargo 的目标目录，编译完各自立即复制二进制。不同工作树的 Wasm、迁移和 Node 依赖留在原处。记录上述构建的耗时，和测量时的 Nix 负载分开。

## 运行与续跑

```fish
bash test/test-e2e.sh
and bash test/test-e2e.sh --benchmark "$work/report" --baseline "$work/v12" --baseline-bin "$work/v12-bin" --jobs 2
```

第一条命令运行完整正确性回归，包含构建中跨机复用、混合冲突、切换与重放、部分发布与重跑、归档损坏、隔离、原快照复验、备份恢复和 GC。第二条命令启动耗时较长的性能矩阵。每个样本单独复制 Worker 测试目录，独立启动 Vite、临时 D1 和回环归档，只有依赖包只读共享。

- 可先在第二条命令末尾加 `--sizes 100`，再用原命令补齐。也可以加 `--sizes 2500 --changes 20 --delays 100` 定点复测某组。默认串行，`--jobs` 指定同时运行的样本数。增加并行度会争用 CPU、Nix 守护进程和内存，优先用同样并行度比较两版。
- 同一输出目录通过临时密钥、运行编号、二进制、Worker、迁移和工具版本固定条件。重跑会跳过成功项，保留失败和中断的目录后重测。变更构建产物请用新目录。若要比较另一次代码修订，使用新目录并加 `--replay-from "$work/report"`。仅选择自己创建的可信目录。该选项会复制相同签名材料和已验收的起点，写入 `seed-versions.json`，默认重新测量两版。若新版本只追加了 D1 迁移，在起点副本上自动执行 `cf d1 migrations apply --local`，并留下 `upgrade.log`。已有迁移被修改时须重新建立起点。未建立的起点从空库生成。省略该选项会生成独立的签名和输入。
- 给 `--replay-from` 另加 `--reuse-baseline` 可以沿用来源中已通过的旧版样本。旧版构建、平台、计量适配器及签名环境必须一致。适配器指纹同时覆盖 D1 的恢复、迁移与回环网关（`metadata-fixture.mjs`），以及计时内的代理启动和停止（`streaming.py`）。包含 100 条路径、0% 变化、无附加延迟的完整报告可用 `bash test/test-benchmark-replay.sh "$work/report" "$work/v12" "$work/v12-bin"` 复核。它会在临时副本中验证同条件能沿用，再逐一改动这两份文件，要求拒绝沿用。每组的 `reusedBaseline` 标记是否沿用。来源中尚未完成的旧版样本会暂缓，可在来源完成后用同一命令续跑，或去掉 `--reuse-baseline` 自行重新测量。
- `bash test/test-e2e.sh --benchmark "$work/report" --summary` 仅从已有样本重建报告。缺少任何一对时仍保存已有数据并以非零退出。可用相同的规模、变化及延迟筛选参数只汇总指定条件。每次汇总会替换报告，省略筛选参数可恢复全矩阵报告。用例发生错误时检查相应私有目录的 `log` 和请求明细。
- 所有私有材料保存在当前用户专用的报告目录。该目录包含临时签名私钥、回执加密密钥、未脱敏的 Store 路径、D1 副本和模拟归档，禁止提交或上传。对外只分享汇总数字。保留该目录、两版二进制和相应 Worker 构建，才能接续原样本。

## 输入与计时

以 100、2,500、5,000、10,000 条业务路径分组。每 100 条含一个根和 99 份正文互不相同的运行依赖，另有一个平台探针。每版每个规模从空 D1 和初始化的回环包开始，执行真实发布、关轮、冻结和轻量验收，服务退出后保存起点。起点记录 `seed=true` 和 0% 业务输入变化，首次上传全部路径。暖轮用 `seed=false` 区分，变化率只表示相对于起点的业务路径变更。测量使用起点副本，分别注入 0、50、100、200 毫秒延迟。每次 Worker 或归档端请求各增加一次往返延迟，身份签发和回执交付不注入延迟。最后的独立复制在计时外进行，保留 Worker 延迟，取消归档延迟。

| 变化 | 变化的业务路径 | 初始覆盖 |
| --- | --- | --- |
| 完全命中 | 无 | 100% |
| 少量变化 | 每组只改根 | 99% |
| 大量变化 | 每组改根及 19 份依赖 | 80% |

每种条件每版一个样本，共 96 个。测量前先由 Nix 实现该组本机路径，并用同一临时密钥签名，包括本轮探针。本机预签不写入 D1 或回环归档，探针仍需在测量时上传。记录该步骤耗时，再进行目标登记、启动构建代理、挂钩执行真实离线 Nix 构建、收尾和整轮轻量验收。这样两版的本机内容都已就绪，变化描述的是相对于远端起点的新增路径。即时发布和上传重叠由常规回归独立验证。各样本的跨机复制均在验收后从空 Store 取得一个根及整组运行依赖，并校验签名和内容。

本机回环注册表采用 256 个待接入连接的队列，为每组 100 条路径的正文和清单突发请求留余量。单次客户端命令最多 6,000 秒，按最大规模每条三次 200 ms 附加往返预留。单次 Nix 调用和代理启动各留 600 秒，单次回执交付留 60 秒。保护时间用于识别卡死，超时保留为失败并重测。实际收尾、续期、冻结和验收以样本时间戳为准。

## 读报告

从 `report.md` 查看各组的对照摘要，正文上传量包含平台探针。

`config.json` 固定两版提交与构建产物身份。`report.json` 中的 `pairs` 仅纳入同机、同输入、同级别、同起点，且前后回执的实际路径、归档身份、签名和引用能逐项匹配的样本。`difference` 为候选减旧版。`startedAtMs`、`verifiedAtMs` 记录各自的墙钟窗口，`overlapMs` 记录计时重合时长。调度器优先填满空闲任务槽，两版可能先后执行。每个条件每版仅测一次，不作中位数或稳定达标判断。失败项单列，保留原始尝试。每个样本可查 `sample.json` 的时刻、`worker.json` 的逐请求 SQL 及 D1 行数、`archive.json` 的模拟服务实际请求和传输，以及回执、冻结快照、代理交付和验收结果。

- `compileMs` 和 `prepSignMs` 是计时前 Nix 对本机输入的准备和签名。整轮 `totalMs` 从目标登记前算到验收完成。收尾 `finishMs` 从 Nix 退出算到会话回执写成。代理退出、回执加密及回环传输、关轮续期、冻结、验收分别计时。
- `phases` 按回环服务收到请求的阶段归属。网关收到请求时即记录，即使上游在返回响应头前断开，该次尝试也会留下未知状态和 D1 计量。任何一次计量缺失都排除整格，保留失败记录以便重测。响应等待、重试和注入延迟已计入实际墙钟时间。`inFlightMs` 是 Worker 与归档服务从接到请求到开始回复的时间并集。跨阶段按边界切开，并发只计一次。客户端可能同时执行其他工作，因此此项不能代表纯空等时间。只读验收不得写入。独立复制的服务请求列在 `independent`。正文上传、下载字节与含清单的总请求体和响应体分开。HTTP 头、TLS 和服务内部流量未计。
- `routes` 按 Worker 端点核对请求、查询、读写行。`medianMs` 为该端点单次回环请求响应时间中位数，`concurrencyMs` 记录从首次请求收到至末次开始回复时，同时有零、一、两批等在途的累计毫秒数。零批在途可能仍在上传归档。客户端排队时间和实际网络等待不能仅凭这些数值拆出。
- `head` 与 `manifest` 计入 OCI 配置和初始化标记等辅助请求。`verifyControls` 只按回执内容身份核对轻量验收的成功请求，分别列出实际覆盖的正文、受控清单、下载及独立复制摘要数。v12.0.1 在平台阶段核对清单，快照验收检查全部正文。候选版在快照验收时集中核对清单和正文。因此应同时比较阶段与整轮。独立复制核对目标根及依赖的 100 份唯一正文，`copied` 保留实际下载次数，包括重试。
- 两版共用测试入口，对单条语句及批处理实际返回的 D1 `meta` 计数。旧版调用的 `first()` 不返回计量，测试适配器在相同 SQL 上执行一次 `all()` 并取首行或指定列，不重复执行 SQL。旧版缺少的代理内存分类和准备阶段明细显示为未知。
- 本机 CPU 竞争、Nix 进程启动、Python 回环服务、Vite、Wasm、本地 D1 和计量代理都影响结果。小正文能突出请求成本，无法代表大包吞吐。此处是单机单平台数据，无法给出 Cloudflare 账单、生产 CPU、真实 GHCR 时延或双平台工作流总时长。后续验证边界见 [ADR-0036](adr/0036-benchmark-cloud-metadata-before-production.md)。
