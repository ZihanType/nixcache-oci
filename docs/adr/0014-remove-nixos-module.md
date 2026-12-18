# 移除 NixOS 模块，保留本地代理

生产环境通过 Cloudflare Worker 读取缓存，无需在每台机器上维护常驻代理。项目停止提供 NixOS 模块，取消 [ADR-0009](0009-share-nixpkgs-lock.md) 和 [ADR-0012](0012-capture-explicit-build-results.md#安装入口) 中关于模块导入和服务配置的约定，保留两种 Nix 打包入口。

发布验收需要独立检查 GHCR 上已发布的产物，因此保留 `nixcache proxy`。验收任务临时启动本地代理，结束后将其关闭，无需部署 Worker。
