# nixcache-metadata

这个 Rust Worker 在认证后从 D1 读取全局生产索引。每个实例绑定独立的 `nixcache-metadata` 数据库和一个目标缓存包。按 [ADR-0028](../../docs/adr/0028-store-cache-metadata-in-d1.md)，归档由原生工具直连 GHCR。Worker 不使用 GHCR PAT、签名私钥、附件密钥或归档正文。

## 验证本地读取

在本目录使用 Rust stable、`wasm32-unknown-unknown` 标准库、Clang、LLVM 和 Node.js 26。以下命令使用 fish。通过 `cargo metadata` 取得本机设置的构建目录。

```fish
cargo install --locked worker-build --version 0.9.0
cargo build --locked -p nixcache
set target (cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
npm ci
env CC_wasm32_unknown_unknown=clang AR_wasm32_unknown_unknown=llvm-ar npm run build
env NIXCACHE_BIN="$target/debug/nixcache" npm test
```

`worker-build` 编译 Wasm，`cf build` 经 Cloudflare Vite 插件装配。测试使用随机数据库 UUID 和临时目录，通过 [cf d1 migrations apply](https://developers.cloudflare.com/d1/reference/migrations/) 显式指定 `--local`，应用本目录的 `migrations/`。然后启动 `cf dev --mode test`，只在回环地址服务。测试密钥按次生成，只有测试入口模拟 GitHub 的公钥地址。无需 Cloudflare 凭据、真实仓库令牌或远端资源。

## 接入受信工作流

普通构建作业赋予 `id-token: write`，使用 GitHub 提供的 [OIDC 令牌请求地址和作业凭据](https://docs.github.com/en/actions/reference/security/oidc)。部署与数据库管理凭据留在独立部署作业。下表中 Worker 侧变量由 `cloudflare.config.ts` 装配。

| 配置 | 所在位置 | 用途 |
| --- | --- | --- |
| `NIXCACHE_D1_ID` | Worker | 已单独创建的数据库 UUID，绑定名为 `DB` |
| `NIXCACHE_WORKFLOW_REF` | Worker | 受信工作流的完整引用，如 `owner/ci/.github/workflows/build.yml@refs/heads/main` |
| `NIXCACHE_REPO` | 两端 | 目标缓存仓库，使用小写 `owner/repo` |
| `NIXCACHE_SOURCE_REFS` | Worker | 允许上传的私有来源分支，如 `["refs/heads/main"]`。默认为 `[]`，public-nix-ci 维持此默认值 |
| `NIXCACHE_METADATA_URL` | 原生工具 | Worker 的 HTTPS 源地址，本地测试可使用 HTTP 回环地址 |
| `NIXCACHE_INPUT_ID_FILE` | 原生工具 | 已核实的本轮输入标识文件，各平台读取相同内容。也可传 `--input-id-file` |
| `NIXCACHE_SOURCE_REF` | 原生工具 | 由受信作业核实的私有配置来源分支。启用限制时必填 |

公共工作流的 `workflow_ref` 不能证明私有配置来源。工作流先核实私有检出和锁文件，启用来源限制时还须核实该提交属于指定分支。原生工具请求的受众绑定服务地址、用途、缓存目标、Run ID、Run Attempt、输入摘要及来源。服务使用 [GitHub 公钥](https://token.actions.githubusercontent.com/.well-known/openid-configuration) 验签，检查时效、仓库、工作流、事件、轮次与受众。首个受信请求在 D1 固定本轮输入与来源。其他平台用新令牌请求也必须一致。私有来源分支策略不改变自动恢复或每日验收的历史范围。

`nixcache metadata` 只报告条目数。空索引输出 `{"entries":0}`，身份被拒绝和服务故障都以非零状态退出，分别报告固定错误。公开日志不包含服务响应、私有输入、路径、摘要或凭据。

## 读取协议

原生 `MetadataClient::from_actions` 保持本轮身份与 HTTP 连接池，`index()` 以 `read` 用途请求短期令牌，向 `POST /v1/index` 发送 Bearer 令牌和 JSON 格式的 `BuildIdentity`。Worker 仅接受该身份结构，成功返回 `ProductionIndex`，内含已发布的 `IndexEntry`。双方共享 [Rust 类型](../nixcache-core/src/metadata.rs)。身份失败返回 401，公钥服务或数据库故障返回 503。只有 200 且可解析为生产索引的响应可以确认空缓存。
