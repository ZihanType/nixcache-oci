Status: ready-for-agent
Blocked by: 06
Resolution: resolved
Resolved on: 2026-12-30

# 完成 CI 检查与工具发行

## 验收条件

- 在[仓库 CI](../../../.github/workflows/ci.yml)检查能可靠识别的类型擦除、遗漏位置和重复附加。结合[类型规则](../../../test/test-rust-types.py)、[语法检查](../../../crates/nixcache-core/tests/numeric_syntax.rs)和运行时测试，覆盖违规示例和合法的 `Option`、第三方接口及已记录位置的转换。说明静态检查的覆盖范围。
- 根清单和三个成员均移除 `thiserror` 直接依赖，保留第三方库所需的传递依赖。核对锁文件、原生构建、独立 GHCR 和[工作区验证](../../../README.md#本地验证)。在 CI 验证 Nix、跨平台及回环场景。
- 按[发行顺序](../../../docs/releases.md#验证与发布顺序)核对三平台实际产物、内容摘要、清单提交与稳定标签。在工单下记录验证结果、源码提交和清单提交，供两个使用方核对。预发行或旧清单不能满足切换条件。

## Comments

[静态检查的范围](../../../docs/adr/0043-error-propagation.md#检查范围)由语法反例、编译失败用例和逐帧断言共同覆盖。三个成员均已移除 `thiserror` 直接依赖。本机通过原生构建、依赖检查、格式化、Clippy、独立 GHCR 的 140 项测试及两组各 350 项工作区测试。关闭日志和开启追踪时，命令结果的 JSON 字节一致。

[合入前验证](https://github.com/ZihanType/nixcache-oci/actions/runs/52712434802)和[独立 Nix daemon 验证](https://github.com/ZihanType/nixcache-oci/actions/runs/52712441104)通过。正式[源码提交](https://github.com/ZihanType/nixcache-oci/commit/ffb4b4d83aa96eab2f562ffd847fb9fec591e01d)与验证分支的文件树一致。[发行流程](https://github.com/ZihanType/nixcache-oci/actions/runs/52714146691)在两种 Linux 架构上分别安装并运行工具。

[清单提交](https://github.com/ZihanType/nixcache-oci/commit/f04d5998c6c2cc7ca69b4deec2562126996ec5cf)紧随源码提交且只改动发行清单。重新下载三份产物，复算的 SHA-256 均与[清单](https://github.com/ZihanType/nixcache-oci/blob/v17.0.0/release-manifest.json)一致。核对了 Apple Silicon 可执行文件的结构、依赖及签名。[稳定标签 v17.0.0](https://github.com/ZihanType/nixcache-oci/releases/tag/v17.0.0)指向该清单提交。
