Status: ready-for-agent
Blocked by: 11
Resolution: resolved
Resolved on: 2026-12-28

# 12 验证三仓集成并发布新工具

在不改变生产缓存的情况下验证候选版本并发布正式工具，让一次性迁移和日常工作流都能使用相同的受验证产物。

关联[规格](../spec.md)中的用户故事 18、19、20、33。

前置工单为 [11 隔离演练迁移、验证后清理和无索引恢复](11-rehearse-migration.md)。

## 验收条件

- [x] 检查工作区依赖、单独的 GHCR 客户端测试、原生构建、格式、静态检查、回环 Nix 端到端测试和三仓工作流契约。核对发行版本与演练版本，影响恢复时重新执行隔离演练。
- [x] 在本机验证 Apple Silicon 可执行文件，不单独为验证二进制启动 macOS Runner。真实平台配置构建仍在对应 Runner 运行。
- [x] 集成审查后按独立目的整理正式提交，核对通过验证的文件树、发布资产、摘要和固定版本。公共及私有仓库使用受控的切换顺序，保证生产在迁移前仍能运行。
- [x] 记录可复核的版本和测试结果。只在确认临时工作流结束后，按完整临时分支引用核对并清理其专属缓存和分支。

## Comments

2026-12-28，已发布 [v14.0.0](https://github.com/ZihanType/nixcache-oci/releases/tag/v14.0.0)，GitHub 将其列为最新正式发行。本机和远端的轻量标签均指向[清单提交 `01016b5`](https://github.com/ZihanType/nixcache-oci/commit/01016b583e8ff384ea0640a1167f6c84d801b39c)。本次未切换生产缓存。

### 版本与验证

- [候选运行 52272866165](https://github.com/ZihanType/nixcache-oci/actions/runs/52272866165) 通过。经[阶段评审](../reviews/09-11.md)和按独立目的整理，工具仓从 `894c710` 到[正式源码 `863b2a5`](https://github.com/ZihanType/nixcache-oci/commit/863b2a54be718463b17ce33ffba81374d0950936) 共 13 个提交。源码树与集成点 `55999f0` 一致，与[工单 11](11-rehearse-migration.md)双平台迁移演练的 `f9deef6` 仅差该工单验收记录。独立恢复演练的 `847fa41` 之后，Rust 代码只改了构建登记时的固定输出路径核对，未影响重建，无需重跑恢复演练。
- [正式发行运行 52278124084](https://github.com/ZihanType/nixcache-oci/actions/runs/52278124084) 的 11 个作业和 [Nix 接入运行 52278124077](https://github.com/ZihanType/nixcache-oci/actions/runs/52278124077) 均通过。覆盖工作区依赖、格式、Clippy、工作区与独立 GHCR 测试、真实 Nix 与回环 GHCR 端到端测试和两种 Linux 安装验证。本机在候选源码上单独运行 GHCR 客户端测试 106 项全部通过，原生构建成功。
- 清单提交的唯一父提交是正式源码，仅改动 [`release-manifest.json`](https://github.com/ZihanType/nixcache-oci/blob/01016b583e8ff384ea0640a1167f6c84d801b39c/release-manifest.json)，文件 SHA-256 为 `9219a296f4f3b10fc0e5fd296f51e1c3db1645aebc8bf8ed8325fa63de3e61fc`。工具集成分支的 `d5e2b05` 与清单提交树号相同。三份公开资产的下载地址、架构、大小、SHA-256 和清单中的 SRI 均经核对，重新生成的清单逐字节一致。

| 发行资产 | 字节 | SHA-256 |
|---|---:|---|
| `nixcache-x86_64-linux` | 12,149,720 | `09b083a11fb99fb916673c62cf8e6fdc6514b0d05f4aa9154c4e787836abc533` |
| `nixcache-aarch64-linux` | 9,621,528 | `e91b2812d82f8818d7b53d1e732ef01c037b11c441cc957601e45a3f8ae7f427` |
| `nixcache-aarch64-darwin` | 9,073,968 | `a9ba21154a50037f9bce8beb297d9155cb01bc0614236eb41ee7ab5c12e6cc9f` |

Apple Silicon 真机上首次安装和再次复用成功。安装件与下载件逐字节一致，Mach-O arm64 架构、最低系统版本、依赖与 `codesign --verify --strict` 均通过。链接器生成的临时签名只验证完整性。版本为 `nixcache 14.0.0`，代理、无交互解密、重建及调度帮助检查通过。未为工具检查单独启动 macOS Runner。

三仓工作流契约通过。公共集成点 `5fffc3f` 的 19 处日常 Action 均固定到 `v14.0.0`，迁移、接续及独立恢复统一固定到正式源码。公共仓通过 Node 测试 78 项、隔离演练 27 项、导入清理 16 项、接续 2 项。合并后复查工作区依赖、发行资产、固定版本及 8 项迁移与接续契约测试，均通过。公共主线继续运行旧版，迁移模板仍选择隔离演练。[工单 13](13-production-cutover.md) 切换前须显式关闭新旧日常调度、排空旧任务，迁移验收通过后再恢复新版日常调度。

### 临时分支清理

确认下列运行均已结束后，对每条完整引用分别执行 `gh cache list --ref <完整引用>`、`gh cache delete --all --ref <完整引用> --succeed-on-no-caches` 并再次列出。按提交核对后删除相应远端分支及两个临时维护标签，复查均已移除。

| 清理运行 | 完整引用 | 已结束运行数 | 缓存数变化 |
|---|---|---:|---|
| [工具 52278514308](https://github.com/ZihanType/nixcache-oci/actions/runs/52278514308) | `refs/heads/platform/01` | 2 | 0 → 0 |
| [工具 52278514308](https://github.com/ZihanType/nixcache-oci/actions/runs/52278514308) | `refs/heads/platform/11-tool` | 5 | 4 → 0 |
| [公共 52278654667](https://github.com/ZihanType/public-nix-ci/actions/runs/52278654667) | `refs/heads/platform/11-verify` | 5 | 0 → 0 |
