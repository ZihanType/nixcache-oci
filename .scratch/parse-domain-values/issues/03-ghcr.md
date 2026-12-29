Status: ready-for-agent
Blocked by: 02
Resolution: resolved
Resolved on: 2026-12-29

# 让 OCI 操作接收明确的身份和清单

## 问题

`VerifiedBlobStream` 丢弃摘要解析结果，其他下载入口可继续使用原始字符串。OCI 索引允许以配置作为子清单，后续 `validate_for` 才拒绝。删除预览的计数和确认值可以被独立修改，删除前会重新预览。

## 验收条件

区分标签、摘要和原始响应。读取、流式校验、清单构造和上传传递相应类型。限制已验证清单、候选及预览的修改。区分协议扩展与本项目要求，保留读取限额和操作前的远程复核。

## Comments

见[规格](../spec.md)与[类型约束](../../../docs/adr/0041-typed-values-and-errors.md)。

读取接口区分 `OciTag` 与 `ContentDigest`，按标签读取时始终访问注册表。保留 `RawManifest` 的原文与摘要，只有通过受控清单构造入口的值可以上传。OCI 外部扩展字段可保留在原文中。重复键、错误的子清单类型、缺失或矛盾的平台在进入业务层前拒绝。[清单测试](../../../crates/nixcache-ghcr/tests/client_manifests.rs)覆盖这些边界。

冻结生产索引时要求账本来自同一缓存包。重试提交复用原始字节，并按[提交约束](../../../docs/adr/0038-return-to-ghcr-publication.md#空包初始化与提交)重新检查各层。读取时区分标签不存在和摘要不符。[提交及探测测试](../../../crates/nixcache-ghcr/tests/retention.rs)覆盖冻结后缺层、可见性延迟、账本编码与探测清单损坏。[删除测试](../../../crates/nixcache-ghcr/tests/oci_deletion.rs)核对预览和执行时范围变化。

[路径清单测试](../../../crates/nixcache-ghcr/tests/path_manifests.rs)沿用原始受信样本，无需重新签署即可恢复同一内容身份。[下载测试](../../../crates/nixcache-ghcr/tests/client_blobs.rs)独立覆盖分段长度、完整流尾摘要和不可读响应头。编译失败用例覆盖丢弃摘要、把原始字符串交给后续接口、替换子清单、伪造候选、修改删除预览和用普通描述符替代已上传账本。

使用模拟后端和固定样本验证。GHCR 独立测试通过 134 项，编译失败文档测试通过 8 项，令牌缓存的 Loom 并发测试通过 7 项。该包全部目标的 Clippy 和格式检查通过。

模拟注册表在删除确认前插入无标签历史，确认值随范围变化失效。调用方按已解析的仓库和摘要发起操作。

[续期测试](../../../test/ghcr_snapshot.py)对复用的根与分片各要求一次远端长度核对。仅检查本地元数据无法发现远端缺层。保留不重传、仅替换账本和不读取 NAR 正文的断言。
