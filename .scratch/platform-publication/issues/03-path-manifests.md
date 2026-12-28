Status: ready-for-agent
Blocked by: 01, 02
Resolution: resolved
Resolved on: 2026-12-28

# 03 按私有路径保存两份 narinfo 和独立绑定签名

每条私有路径有一份独立不可变清单，日常读取从索引取得相同信息。归档正文按压缩摘要共享，单份清单能在丢失索引后证明路径和归档的对应关系。

关联[规格](../spec.md)中的用户故事 5、12、13、26、29。

前置工单为 [01 验证长注解和共享正文的保留行为](01-registry-proof.md)、[02 恢复纯 GHCR 的分片索引、账本和读取](02-ghcr-snapshot.md)。

## 验收条件

- [x] 从同一份已核实的信息生成索引条目和清单顶层的一条标准多行 narinfo 注解。清单只有一个压缩 NAR 层，不额外上传 narinfo 正文或进行 Base64 包裹。
- [x] 验证标准 Nix 签名，并用已有密钥独立签署路径与压缩归档身份。核对绑定、归属、压缩大小及唯一层，篡改或截断均拒绝。
- [x] 两个路径共用正文时产生两条索引记录、两份清单和一个正文。跨平台同路径复用同一有效清单，续期免写，重压缩后旧快照仍指向原来的版本。
- [x] 实际写入及回读覆盖长注解、空引用、共享正文和重试。普通代理不为每个命中额外请求清单。

## Comments

2026-12-28，本地 `integration/platform-publication` 从 `6bf7e36` 快进至 `3319e23`。实施时原生构建、严格 Clippy、依赖规范及改动文件格式检查通过。单独测试 `nixcache-ghcr` 117 项、`nixcache-core` 30 项、`nixcache` 93 项均通过。全仓格式检查仍报告 8 个未改动文件的既有导入顺序和空行差异。合入后复查 `git diff --check 6bf7e36..3319e23` 与 `python3 test/test-workspace-deps.py` 均通过。

内存注册表测试从单份路径清单完整回读超过 1 MiB 的已签名 narinfo，并拒绝归属、绑定、引用、末尾换行、大小和唯一层不符的清单。真实 GHCR 的注解和共享正文实测见 [01](01-registry-proof.md)。本次 `bash test/test-e2e.sh --ghcr-snapshot` 使用原生 Nix、临时密钥、隔离 Store 和回环 GHCR，验证空引用、跨平台重试沿用已有清单、纯续期免写清单、两条路径共享正文、代理只读索引及正文，以及重压缩后按旧快照读取原版。未访问真实凭据、钥匙串或云端，未运行旧 D1 全套测试。

旧 `nar-v1` 清单仅供迁移辨认，正式工具已禁止补建旧清单及执行旧版回收。后台上传和回执合并见 [05](05-overlap-uploads.md)、[06](06-publish-once.md)。新版隔离、修复与回收见 [07](07-protect-archives.md)，完整枚举及重建索引见 [09](09-recover-index.md)。本次未切换生产服务。
