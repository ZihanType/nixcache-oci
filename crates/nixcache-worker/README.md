# nixcache-worker

这是供 Cloudflare Workers 使用的通用 Nix 缓存读取核心。一个实例读取一个 GHCR 包的全局索引。索引和分片缓存在实例内存中，无需 KV。生产部署和访问控制由使用方维护。

## 在本地构建和验证

在此目录中使用 Rust `stable`、`wasm32-unknown-unknown` 目标、`worker-build 0.9.0` 和带 npm 的 Node.js 26。只构建核心时运行 `worker-build --release`，发行入口为 `build/worker/shim.mjs`。

要连接自己的缓存，在本目录新建已被 Git 忽略的 `.dev.vars`，将示例值换成 GitHub 仓库名和只读令牌。不要把令牌写入共享配置。

```dotenv
NIXCACHE_REPO=owner/repo
GITHUB_TOKEN=your-read-only-token
```

安装锁定的开发依赖并启动本地服务。

```fish
npm ci
and npm run dev
```

`npm run dev` 先编译 Rust，再通过 [Cloudflare CLI](https://developers.cloudflare.com/cf/projects/) 的 `cf dev` 和 Vite 插件启动本地 Worker。访问 [缓存信息](http://127.0.0.1:8787/nix-cache-info) 检查服务。查询真实缓存会向 GHCR 发出请求。修改 Rust 后重新运行该命令。

已有构建结果时，可用 `npm exec -- cf dev --mode smoke` 启动 CI 测试入口，无需配置仓库或令牌。在另一个终端从本目录运行 `node ../../scripts/smoke-worker.mjs` 完成验证。

普通开发模式的默认值见 [cloudflare.config.ts](cloudflare.config.ts)。

| 变量 | 含义 |
| --- | --- |
| `NIXCACHE_BASELINE_TAG` | 默认为 `cache-index`，全部平台共用。 |
| `NIXCACHE_INDEX_TTL` | 内存索引的有效秒数，默认为 30。 |
| `NIXCACHE_UPSTREAM_CACHES` | 明确缺失时允许回源到 `https://cache.nixos.org`，空字符串关闭回源。禁止重定向到其他上游。 |
| `NIXCACHE_NAR_DELIVERY` | `proxy` 通过 Worker 转发内容，`redirect` 允许返回临时下载链接。 |

## 接入私有缓存

核心使用令牌读取 GHCR。将核心直接暴露给公网会让访问者获得读取权限。私有部署应先在入口校验客户端凭据，再调用核心。避免向上游传递客户端认证头，避免记录临时链接。缺失返回 404，后端错误应使请求失败。

[public-nix-ci](https://github.com/ZihanType/public-nix-ci/tree/main/nix-cache) 维护私有入口和部署验收。正式发行后，消费者可以用 `actions/worker` 下载并校验与 Action 同版的核心压缩包。
