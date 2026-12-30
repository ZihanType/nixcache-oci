Status: ready-for-agent
Blocked by: 02
Resolution: resolved
Resolved on: 2026-12-30

# 迁移 nixcache-ghcr 的传输与协议错误

核对[请求适配](../../../crates/nixcache-ghcr/src/tokio_reqwest.rs)、[传输错误](../../../crates/nixcache-ghcr/src/error.rs)和[读取重试](../../../crates/nixcache-ghcr/src/client/request.rs)。同一调用位置可收到不同状态，必须保留具体错误和实际观测。

## 验收条件

- 模拟鉴权失败、归档缺失、超时、内容冲突和连接中断。保持请求重试条件和次数，逐次记录失败，恢复成功后仍能取得先前的传播链。
- 在错误构造前去除签名地址。用合成输入核对诊断不含凭据，仍可查询底层 I/O 类别，保留可用的 HTTP 状态、预期值与实测值。
- 覆盖[分段响应](../../../crates/nixcache-ghcr/src/range.rs)和流尾错误。单独运行 `cargo nextest run --locked -p nixcache-ghcr`，验证成员独立启用所需功能。

## Comments

GHCR 独立运行 139 项测试通过，包括读取成功前连续两次失败、重试次数上限、超时和连接中断、流尾、范围、权限及内容冲突。请求错误先移除 URL，超限错误创建前舍弃签名地址。保留 TransportError 和 OciError 的区分，前者用于读取重试判断，后者保留归档身份和协议证据。下游测试通过编译检查。
