Status: ready-for-agent
Blocked by: 06

# 完成 CI 检查与工具发行

## 验收条件

- 在[仓库 CI](../../../.github/workflows/ci.yml)检查能可靠识别的类型擦除、遗漏位置和重复附加。结合[类型规则](../../../test/test-rust-types.py)、[语法检查](../../../crates/nixcache-core/tests/numeric_syntax.rs)和运行时测试，覆盖违规示例和合法的 `Option`、第三方接口及已记录位置的转换。说明静态检查的覆盖范围。
- 根清单和三个成员均移除 `thiserror` 直接依赖，保留第三方库所需的传递依赖。核对锁文件、原生构建、独立 GHCR 和[工作区验证](../../../README.md#本地验证)。在 CI 验证 Nix、跨平台及回环场景。
- 按[发行顺序](../../../docs/releases.md#验证与发布顺序)核对三平台实际产物、内容摘要、清单提交与稳定标签。在工单下记录验证结果、源码提交和清单提交，供两个使用方核对。预发行或旧清单不能满足切换条件。
