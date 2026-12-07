# 直接下载和校验发行工具

消费者已有跨平台预编译工具，但安装器仍通过 `nix build #cache-builder-bin` 将文件复制进 store。全新 Runner 因此需要求值 nixpkgs 并下载打包用的 stdenv，macOS 还会拉取编译器及 Apple SDK；这部分安装开销与运行发行工具无关。

安装器仅使用 Node.js 下载当前 Action 发行清单中的 builder 和 proxy，以 SHA-256 校验内容，在两个文件均验证成功后才启用工具目录。移除 `source` 输入和源码安装入口，不再依赖 Nix；下载失败即停止。保留固定发行标签及版本输入优先级，并接受 Node.js 20+ 的安装器依赖，与现有 Worker 安装器使用相同运行环境。由于移除公开输入，以 `v2.0.0` 发布此变更。

Linux 的 musl 发行二进制与 macOS 原生发行二进制可直接执行；三个发行平台的 CI 均在禁止调用 Nix 的条件下下载、校验和运行真实工具。Nix 包接口继续服务通过 Nix 管理工具的消费者。
