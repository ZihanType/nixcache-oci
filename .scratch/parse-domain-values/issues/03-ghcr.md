Status: ready-for-agent
Blocked by: 02

# 让 OCI 操作接收明确的身份和清单

## 问题

`VerifiedBlobStream` 丢弃摘要解析结果，其他下载入口可继续使用原始字符串。OCI 索引允许以配置作为子清单，后续 `validate_for` 才拒绝。删除预览的计数和确认值可以被独立修改，删除前会重新预览。

## 验收条件

区分标签、摘要和原始响应。读取、流式校验、清单构造和上传传递相应类型。限制已验证清单、候选及预览的修改。区分协议扩展与本项目要求，保留读取限额和操作前的远程复核。

## Comments

见[规格](../spec.md)与[类型约束](../../../docs/adr/0041-typed-values-and-errors.md)。
