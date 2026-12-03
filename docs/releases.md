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
