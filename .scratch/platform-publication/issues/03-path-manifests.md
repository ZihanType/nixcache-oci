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

内存注册表验证了超过 1 MiB 的签名 narinfo 回读、绑定篡改和共享正文。真实服务范围见 [01](01-registry-proof.md)。生产格式见[路径清单](../../../docs/adr/0039-store-narinfo-per-path.md)。

[原始验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/platform-publication/issues/03-path-manifests.md)
