# 工具发行与消费

本 fork 编译和发布三个平台的 `nixcache-builder`、`nixcache-proxy`，以及通用 Worker Wasm 核心。使用方直接安装发行产物；私有读取认证、双平台网关和 Cloudflare 部署由使用方管理。

## 版本一致性

使用完整的发行版本标签，例如 `ZihanType/nixcache-oci/install@v1.0.0`。Action 默认读取同一标签内的 `nix/binaries.json`，清单包含产物地址、内容散列和实际构建源码提交。

`version` 输入只用于显式选择其他工具版本；工作目录中的通用 `VERSION` 环境变量和 `.nixcache-version` 不再静默覆盖 Action 的发行版。其他第三方 Action 使用维护中的大版本标签；Rust 工具链的 `stable`、`nightly` 是工具链渠道。

## 验证与发布顺序

1. 在维护分支完成格式化、Clippy、依赖更新和功能修复；功能修复与回归测试一同提交。
2. Rust 检查可以本机执行；CI 验证 native、Wasm、Loom、Nix、VM、安装器和 OCI 集成。
3. 推送 main 后，发行工作流再次通过质量门禁，并构建 Linux x86_64、Linux ARM64、Darwin ARM64 工具。macOS 固定使用 `macos-26`，等待可用 Runner。
4. 发布不可覆盖的 `bin-<源码提交>` 产物，并由机器人提交校验清单。发行流程复用质量门禁生成的 Linux x86_64 工具和 Worker 核心，不向生产 GHCR 缓存写入数据。
5. 确认清单所属源码及发行运行成功后，在清单提交上创建稳定发行标签和 GitHub Release。这样标签内的工具、核心和校验信息是完整可消费的版本。

首次 fork 发布前，继承的清单仍可能指向原上游产物；必须完成本 fork 的首次发行，再将消费者切换到稳定标签。临时验证分支和快照在正式验证完成后删除，不进入 main 历史。

## 消费 Worker 核心

```yaml
- uses: ZihanType/nixcache-oci/worker@v1.0.0
  id: core
  with:
    path: worker-package
```

该 Action 下载并校验核心压缩包，输出 `digest` 和 `revision`。消费者将认证、路由等入口与核心组装成部署包，以核心内容散列和自己的入口摘要作为缓存键；无需在消费者编译 Rust。

KV 读取和写入默认关闭，可分别用 `NIXCACHE_KV_READ=true`、`NIXCACHE_KV_WRITE=true` 显式启用。关闭时无需 KV 绑定；开启时使用 SDK 的 JSON 序列化，并校验分片条目数量和 Merkle 散列。

## 依赖更新

Dependabot 检查 Cargo 和 GitHub Actions 更新；Nix 锁文件更新工作流生成可下载审阅的差异。Wasm 测试运行器版本从 Cargo.lock 读取，避免绑定生成器和测试 CLI 版本不一致。Worker SDK 升级时同时核对 worker-build、Wrangler 及真实本地运行时验证。

## 上传计量

原生写入客户端设置 `NIXCACHE_UPLOAD_JOURNAL=/绝对路径/uploads.jsonl` 后，以 JSONL 记录每个上传请求的开始和结束；父目录须预先创建。只记录匿名请求编号和 HTTP 客户端实际消费的请求体大小，不保存凭据、地址或内容。HEAD 命中已有 blob 时为零；重试、重复清单 PUT 和发布账本均分别计量，不等于存储净增量。未启用时保持原有行为；只读代理不打开计量文件。

计量文件先追加 `journal/version=1`，再为非空请求追加 `begin/id` 和 `end/id/body_bytes`。正常失败或取消按已消费部分结算；进程被强制终止或写文件失败可能缺少结束记录，消费方必须显示统计不完整，不得把缺失量当作零。文件只做逐请求追加，不为每个流分片写入磁盘。原有回执 `stats.total_bytes_uploaded` 是逻辑内容大小，不能用作实际上传量；捕获 Summary 因此不再展示该旧计数。

## 发布进度

`promote --track-uploads` 默认将进度输出到 stdout，不依赖 `RUST_LOG`。日志按平台显示索引分片读取、回执读取、NAR 受控清单准备、分片写入、账本写入、原子提交及平台入口同步；批处理显示完成数、总数、百分比和耗时，每 100 项或每 15 秒更新一次。计数只在对应操作成功后增加，失败时报告已完成数量；日志写入失败不改变发布结果。所有阶段在原异步任务中执行，不启动后台心跳任务。

输出只含阶段、平台和数量，不输出凭据或内容；NAR 清单准备是复用或建立受控版本，不代表重新上传归档字节。GC 复用索引操作时关闭该进度，继续保持 stdout 为 JSON 机器结果。已启动的旧版 CI 不会因代码更新中途改变日志行为。
