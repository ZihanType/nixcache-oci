# 在 Linux 构建和检查 macOS 发行工具

为避免 macOS Runner 排队超时阻塞整轮构建，由 Linux 使用 Zig 交叉编译 Apple Silicon 版本，随仓库维护实际引用的系统框架链接声明，运行时仍使用 macOS 的系统证书信任链。安装器继续通过 Node.js 直接下载固定版本的工具，校验 SHA-256 后启用，避免为安装预编译工具引入 Nix 构建依赖。

## 影响

生成正式清单前须通过两种 Linux 架构的安装运行检查和 macOS 产物的静态检查。静态检查无法证明系统框架能正确加载或 HTTPS 请求能成功，因此在切换发行标签后的 [Darwin 缓存构建](../releases.md#在缓存构建中验证-apple-silicon-工具)中验证实际运行。这样可使用真实配置和现有的 Apple Silicon 作业，避免为同一版本重复排队。
