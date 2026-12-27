# 用 Rust 交付元数据 Worker，通过 cf 部署

沿用早期 Worker 的 Rust 和 WebAssembly 工具链，让元数据服务与原生客户端共用数据类型和校验规则。工具仓维护 Worker、D1 表结构与迁移、通用部署 Action，交付可核验的版本化产物。使用方负责生产资源绑定、授权和独立部署，普通构建不持有 Cloudflare 管理凭据。

使用 [worker-build](https://developers.cloudflare.com/workers/languages/rust/) 编译 Rust，通过 [Cloudflare CLI `cf`](https://developers.cloudflare.com/cf/projects/) 和 Cloudflare Vite 插件完成开发、构建与部署，通过 [`cf d1 migrations`](https://developers.cloudflare.com/d1/reference/migrations/) 管理数据库迁移。配置和生成的加载代码只负责装配，业务逻辑写在 Rust 中，构建与发布流程不使用 Wrangler。

旧网关的共享口令、GHCR 访问和归档传输职责不随工具链恢复。每台设备使用可以单独列出和撤销的元数据读取令牌，服务端仅保留设备授权信息和令牌校验值。归档读取仍遵循 [ADR-0028](0028-store-cache-metadata-in-d1.md)。

管理员在本机通过 `nixcache device` 调用 `cf` 管理设备授权，随机令牌在本机生成，默认长期有效，支持逐台撤销。普通读取设备不需要 Cloudflare 管理权限，Worker 不提供设备管理接口。
