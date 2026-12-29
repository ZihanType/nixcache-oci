# 按原生任务选择 Cargo 缓存范围

[CI](../.github/workflows/ci.yml) 和[发行工作流](../.github/workflows/release-and-cache.yml)按任务分别选择缓存范围。下载缓存可以共享，跨轮复用编译结果要权衡传输、清理和编译耗时。

| 方案 | 每次构建成功后保存的内容 |
| --- | --- |
| A | 只保存 Cargo 下载的依赖，下一轮重新编译 |
| B | 保存下载依赖和第三方编译结果，保存前清除工作区成员产物 |
| C | 保存下载依赖和完整的 `target/` |

[同源对照实验](https://github.com/ZihanType/nixcache-oci/actions/runs/50633668719)使用相同工具链和源码，每组预热一次，在新 Runner 连续测量三轮。下表为任务耗时中位数（秒），包含构建、测试和缓存处理，排除预热和排队。

| 任务 | A | B | C | 选用 |
| --- | ---: | ---: | ---: | --- |
| Clippy | 61 | 24 | 23 | C |
| 原生单测 | 390 | 153 | 159 | B |
| x86_64 发行和测试工具 | 260 | 187 | 188 | B |
| ARM64 两个发行工具 | 214 | 215 | 219 | A |

Clippy 保留完整目录可省清理步骤。原生单测清理工作区产物后缓存小约 327 MiB。ARM64 两个目标只在同轮共享编译目录，跨轮复用没有缩短中位时间。三个目标各自的 12 份样本摘要一致。工具链或 Runner 变化后应重新测量，几秒的差距可能来自波动。

x86_64 正式工具与回环测试工具使用[同一构建脚本](../scripts/build-release-tool.sh)，避免再次编译原生依赖。第二次构建由[127 秒](https://github.com/ZihanType/nixcache-oci/actions/runs/50617895215/job/156188967305)降至[75 秒](https://github.com/ZihanType/nixcache-oci/actions/runs/50634332240/job/156240519262)。缓存键与清理范围见[发行构建](releases.md#release-构建)。
