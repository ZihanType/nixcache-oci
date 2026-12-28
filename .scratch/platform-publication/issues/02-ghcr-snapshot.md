Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-28

# 02 恢复纯 GHCR 的分片索引、账本和读取

从空私有包建立可读取的纯 GHCR 快照。读取方仅依赖可信索引及归档，可以直接验证后续版本是否完整提交。

关联[规格](../spec.md)中的用户故事 7、8、19、33。

无前置工单，可直接开始。

## 验收条件

- [x] 从初始化到首次写入、回读和纯续期在回环端到端测试中可重现。拒绝匿名可读的包，无法证明私有性时不上传用户内容。
- [x] 只改写变化的非空分片，生产清单同时引用索引根、分片和账本。纯续期复用全部索引内容，单次更新入口并回读，不能暴露未提交内容或混合新旧版本。
- [x] 独立读取方能按摘要读取指定快照，校验层身份、大小、签名和引用，取得 narinfo 和正文。损坏或丢失的分片、账本不得视为空缓存或悄悄回源。
- [x] 正常读取不逐条请求归档清单，不依赖 Worker 和 D1。保留复用已核实的元数据、下载校验和分段读取能力。

## Comments

2026-12-28，本地 `integration/platform-publication` 从 `588533a` 快进至 `e7ba3de`，保留空包初始化（`15c0ce5`）与快照提交和读取（`a4e928d`）两项提交。实施时原生构建及两种配置的工作区 Clippy 通过，`nixcache-ghcr` 单独测试 114 项、`nixcache-core` 30 项、`nixcache` 93 项通过。

合入后复查 `git diff --check 588533a..e7ba3de`、`python3 test/test-workspace-deps.py` 和 `bash test/test-e2e.sh --ghcr-snapshot` 均通过。原生 Nix 2.35.6+1 使用临时密钥、独立 Store 和回环 GHCR，按旧摘要下载验签，验证分段读取、纯续期只换账本、跨分片新增、未提交内容不可见及异常快照拒绝读取。未访问真实凭据或云端。

首次写入使用 `test-ghcr` 下的 `snapshot-fixture`。按路径清单和绑定签名由 [03](03-path-manifests.md) 补齐，个人设备无交互凭据由 [04](04-read-only-proxy.md) 验收。后台上传与正式回执统一发布见 [05](05-overlap-uploads.md) 和 [06](06-publish-once.md)。本次未切换生产服务。
