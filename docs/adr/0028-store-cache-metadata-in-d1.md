# 在 D1 管理缓存元数据，GHCR 保留归档

[现有生产清单](0018-commit-index-and-ledger-together.md)把索引和账本一起提交，单个产物生效也要更新全局入口。为支持构建过程中频繁、独立的发布，下一版由 Cloudflare Worker 访问 D1，统一管理全局生产索引、上传时间账本和待回收记录。GHCR 继续保存按内容寻址的 NAR 及其受控清单，归档传输直接连接 GHCR。

这改变了 [ADR-0008](0008-ghcr-only.md) 的存储边界，也增加了读取和发布对 Cloudflare 的依赖。两个存储之间没有共同事务，发布前必须确认归档已经就绪，回收前必须确认所有平台都已解除引用。沿用 [ADR-0026](0026-read-private-cache-with-local-proxy.md) 的只读本地代理，个人设备不承担发布职责。

## 访问权限和容量

允许 Cloudflare 处理可查询的明文路径、引用和签名等元数据。所有访问均需认证，公开日志不得披露私有信息。每台设备分别使用可撤销的 Worker 只读凭据和 GHCR 只读 PAT，保存在系统凭据库。CI 通过 [GitHub Actions OIDC](https://docs.github.com/en/actions/concepts/security/openid-connect) 获得短期授权。Worker 不接收 GHCR PAT、NAR 正文、签名私钥或附件密钥。

以 [Workers Free](https://developers.cloudflare.com/workers/platform/limits/) 和 [D1 Free](https://developers.cloudflare.com/d1/platform/pricing/) 为约束，按实际请求、CPU 时间、扫描和写入行数及存储占用验证预算。预算耗尽时报告服务故障，禁止将其解释为路径不存在。

按 [ADR-0019](0019-rebuild-only-for-storage-format-changes.md) 原名重建，从空缓存启用，不迁移旧索引。本次切换到 D1 如需清空旧缓存，已获一次性授权整包删除 `ghcr.io/zihantype/public-nix-ci-private/nix-cache`，无需再次询问。实际切换时先只读预览，核对完整包名和归属，无法核实时停止，缓存已空则跳过删除。普通初始化、构建、发布和 GC 均不得触发整包删除。

按原名初始化时只写无私有信息的标记。确认原名包为私有且匿名拉取被拒绝后才能上传私有内容。

## 数据和读取

采用关系表分别表达路径与引用、归档、保留期限、发布操作、验收快照标识、待回收记录和设备授权，移除原有的索引分片及 Merkle 树。具体拆表和索引选择用真实负载下的读写量校验。产物签名、路径与内容冲突检查、归档摘要和大小校验继续生效。

代理启动时在内存中建立完整生产索引，随后增量同步新增、变更和移除。合并并发未命中查询，远端确认缺失后才能按策略回源。构建前的覆盖率基线独立保留，本轮新发布的条目不会计入基线。

## 恢复边界

D1 是可变元数据的唯一权威来源。GHCR 不保留在线索引和账本副本，避免故障时两个来源给出不同的发布或续期结果。通过 [D1 Time Travel](https://developers.cloudflare.com/d1/reference/time-travel/) 和[独立备份](0033-restore-cache-without-device-access.md)恢复元数据。回退数据库无法恢复已经回收的归档，重新开放读取和回收前必须与 GHCR 核对实际归档和存活引用，不能直接重放旧的删除任务。
