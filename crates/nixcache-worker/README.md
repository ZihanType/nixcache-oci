# nixcache-worker

这是供 Cloudflare Workers 使用的通用 Nix 缓存读取核心。一个实例读取一个 GHCR 包的全局索引。索引和分片缓存在实例内存中，无需 KV。生产部署和访问控制由使用方维护。

## 在本地构建

在此目录中使用与 CI 一致的 Rust `stable`、`wasm32-unknown-unknown` 目标和 `worker-build 0.9.0`。构建结果的入口为 `build/worker/shim.mjs`。Cargo 为这个 crate 保留符号，供 wasm-bindgen 读取功能元数据。

```fish
worker-build --release
cp -n wrangler.toml.example wrangler.toml
```

将 `wrangler.toml` 中的 `NIXCACHE_REPO` 改为 GitHub 仓库名 `owner/repo`。在本地用 Wrangler 的 Secret 机制提供只读 `GITHUB_TOKEN`，不要把令牌写入模板。确认配置后可以用 `wrangler dev --local` 验证。即使使用本地 Wrangler，真实包配置仍会向 GHCR 发出请求。

| 变量 | 含义 |
| --- | --- |
| `NIXCACHE_BASELINE_TAG` | 默认为 `cache-index`，全部平台共用。 |
| `NIXCACHE_INDEX_TTL` | 内存索引的有效秒数，模板设置为 30。 |
| `NIXCACHE_UPSTREAM_CACHES` | 未命中的上游缓存，支持空白或逗号分隔。调用方自行处理回退时设为空字符串。 |
| `NIXCACHE_NAR_DELIVERY` | `proxy` 通过 Worker 转发内容，`redirect` 允许返回临时下载链接。 |

## 接入私有缓存

核心使用令牌读取 GHCR。将核心直接暴露给公网会让访问者获得读取权限。私有部署应先在入口校验客户端凭据，再调用核心。避免向上游传递客户端认证头，避免记录临时链接。缺失返回 404，后端错误应使请求失败。

[public-nix-ci](https://github.com/ZihanType/public-nix-ci/tree/main/nix-cache) 维护私有入口和部署验收。正式发行后，消费者可以用 `actions/worker` 下载并校验与 Action 同版的核心压缩包。
