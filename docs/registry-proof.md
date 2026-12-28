# GHCR 长注解与共享正文验证

[独立工作流](../.github/workflows/registry-proof.yml)验证[按路径保存 narinfo](adr/0039-store-narinfo-per-path.md)需要的两项注册表行为。合入后从本仓库的 `main` 手动运行，不接受包名或其他输入。仅 CI 持有当前作业的 `GITHUB_TOKEN`，授予 `contents: read` 和 `packages: write`。删除还依赖发布仓库对这个新包的[管理权限](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry#authenticating-in-a-github-actions-workflow)。

## 检验范围

每次尝试以运行编号、尝试编号和随机 UUID 分配独立包 `nixcache-proof-<run>-<attempt>-<uuid>`。只上传合成正文和 OCI 空配置，不使用生产缓存包、私有配置、签名密钥或个人凭据。测试包即使公开也只包含合成数据，生产缓存仍须私有。

1. 预检同名包，已存在则停止。建立旧版清单和两份不同路径的清单，各自的唯一层都指向同一份正文。下载核对正文，按本地清单摘要、唯一标签和版本编号复核旧版后删除该版本。待版本列表不再含旧版，再按标签和摘要回读两份路径清单，重新下载正文并核对字节。只允许正文下载无凭据地跳转到 [GitHub 容器 CDN](https://docs.github.com/en/actions/reference/runners/github-hosted-runners#communication-requirements-for-github-hosted-runners)。
2. 分别写入净长为 16 KiB、64 KiB、256 KiB 和 1 MiB 的多行自定义注解。按标签及本地计算的摘要回读每份清单，逐字节比对完整 JSON，包含末尾换行和模拟签名。某档失败仍能检查其他档，不截断样本。
3. 清理前再次核对包名、所有者、包编号、版本总数、标签和摘要。只删除本轮完整核实过的测试包，复查 API 返回 404，不直接删除 Blob。观察到外来版本或身份不符立即停止操作。失败后可用运行和尝试编号定位残留，必须重新核实归属，不得按前缀批量删除。

## 结果判读

以同一次 Actions 尝试的步骤结论为准。四档注解、共享正文和最终清理都要通过。HTTP 拒绝保留状态码。客户端单份回读限额为 2 MiB，超限、传输中断和内容不一致分开报告。某一档失败不足以推断服务精确上限。正文试验仅验证删除后的实际下载，不能推断未来的保留时间。样本不验证 Nix 签名或真实归档格式。

本地使用 Node.js 26 运行回环测试。测试入口固定模拟凭据和回环地址，不接触真实服务。回环结果不能代替 GHCR 实测。

```fish
node --test test/registry-proof.test.mjs
```

## GHCR 实测记录

- [首次尝试](https://github.com/ZihanType/nixcache-oci/actions/runs/52249364449)在校验上传会话地址时停止，未上传清单，无法判断注解容量。原脚本错误地要求会话使用固定的包路径。修正后沿用仓库[同源校验](../crates/nixcache-ghcr/src/backend/endpoint.rs)，按 [OCI Distribution 上传约定](https://github.com/opencontainers/distribution-spec/blob/main/spec.md#post-then-put)保留原始会话参数，并拒绝显式指向其他包的地址。
- [修正后的运行](https://github.com/ZihanType/nixcache-oci/actions/runs/52249564828/job/161577420339)使用提交 `36c2166`。16 KiB、64 KiB、256 KiB、1 MiB 四档注解均成功写入并按标签和摘要逐字节回读。按编号删除旧版后，两份路径清单和共享正文仍与原字节一致。本轮隔离包已删除并复查。1 MiB 为本轮验证到的最大样本，更大的注解未测。
