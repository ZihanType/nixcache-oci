Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-29

# 保留解析后的路径、摘要和时间

## 问题

`canonical_digest_bytes` 校验后继续解码原文。大写输入能被解析并规范化，直接将原文交给私有解码函数会触发不可达分支。现有分片描述符限制小写，未发现外部输入直达此分支。路径名包含指纹分隔符时能生成随后无法解析的指纹。

## 验收条件

区分完整路径、路径基名、路径散列、归档摘要和分片身份。大小必须为正的场合不接受零。使用解析后的值解码和比较，参与签名与摘要的原文按字节保留。验证路径、引用、deriver、可选元数据和受控修改，检查固定编码样本。

## Comments

见[规格](../spec.md)与[类型约束](../../../docs/adr/0041-typed-values-and-errors.md)。

[路径和元数据反例](../../../crates/nixcache-core/tests/validation.rs)覆盖指纹分隔符、完整引用与派生路径的归一化、正大小、签名格式、分片编号和大写归档摘要的解码。[Nix 路径输入测试](../../../crates/nixcache/src/nix/driver.rs)区分可扩展的外部响应与完整回执。[编译失败测试](../../../crates/nixcache-core/src/lib.rs)检查身份混用、丢弃解析结果、未解析的验签公钥以及零大小渲染。

[分片编码](../../../crates/nixcache-core/src/sharding.rs)保留固定摘要样本。[受信路径清单测试](../../../crates/nixcache-ghcr/tests/path_manifests.rs)使用原有 path-v1 清单和摘要验证复用，未重新排版或签名。

构建目标登记的外层计划由本项目定义，未知字段会被拒绝。内部目标数组直接来自 Nix 预演，与构建结果共用[派生和输出投影](../../../crates/nixcache/src/server/build/graph.rs)。扩展的时间字段不会授予路径权限。非法完整路径在两个入口均会失败。
