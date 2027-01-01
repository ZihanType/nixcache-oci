# 工具发行与消费

发行产物包括三个平台的 `nixcache`。稳定标签指向包含已验证产物清单的提交，`release-manifest.json` 的 `version` 记录编译这些产物的源码提交。

## 产物与安装

| 系统 | 发行文件 |
| --- | --- |
| x86_64-linux | `nixcache-x86_64-linux` |
| aarch64-linux | `nixcache-aarch64-linux` |
| aarch64-darwin | `nixcache-aarch64-darwin` |

在工作流中用完整发行标签选择 Action 及其配套工具。`actions/install` 通过 Node.js 26 读取同版清单，按当前平台校验 PATH 中的 `nixcache`。SHA-256 匹配时复用并输出 `installed=false`。工具缺失、不可读或校验不符时下载到独立目录，校验通过后才设置执行权限、加入 PATH 并输出 `installed=true`。两种情况都通过 `bin-path` 返回工具目录。安装过程不调用 Nix。

## 验证与发布顺序

1. 在维护分支完成格式化、Clippy、依赖更新和功能修复；功能修复与回归测试一同提交。
2. Rust 检查可以在本机执行。CI 验证原生工具、Loom、安装器和 OCI 集成，并用真实 Nix 检查缓存的读写与签名。
3. 推送 main 后，[发行工作流](../.github/workflows/release-and-cache.yml) 再次通过质量门禁，在 Linux 上生成全部产物。Linux x86_64 工具复用质量门禁的产物。Apple Silicon 工具必须通过静态检查，构建失败或产物缺失时停止发布。
4. 发布不可覆盖的 `bin-<源码提交>` 预发行。机器人从三份真实资产生成候选清单。`release` 是 CLI 版本，`version` 是 40 位源码提交，`nixcache` 按平台记录 URL 和 SHA-256 SRI。Linux x86_64 和 ARM64 分别在禁用 Nix 的环境中下载、校验并运行工具，两者通过后才能将清单单独提交到 main。
5. 核对清单和源码提交之间只有该文件变化。重新下载全部三份资产并复算摘要。全部通过后，才在清单提交创建稳定标签和 GitHub Release。预发行和带 `[skip ci]` 的清单提交不会自动创建稳定发行。
6. 公共工作流的 Action 与私有配置的 Flake 输入固定到同一稳定标签。仅更新对应的锁节点，核实锁定提交等于清单提交。同步核对调用方的 Action 输入，特别是[回收期限](operations.md#查询与回收)和[独立发布凭证的保留天数](operations.md#历史报告)。

在真实资产可用前，源码版本可以领先仓库中上次生成的清单。此时使用源码构建验证，不能拿旧清单安装新版，不能用测试版或手填摘要替代实际发行件。标签发布前在清单提交核对以下条件。

```fish
set -l revision (jq -er .version release-manifest.json)
git diff --exit-code "$revision" HEAD -- . ':(exclude)release-manifest.json'
and set -l release (cargo metadata --locked --no-deps --format-version 1 | jq -er '.packages[] | select(.name=="nixcache") | .version')
and jq -e --arg release "$release" '.release == $release and (.nixcache | keys) == ["aarch64-darwin","aarch64-linux","x86_64-linux"]' release-manifest.json
```

## 在 Linux 构建 Apple Silicon 工具

发行工作流使用 Rust 的 `aarch64-apple-darwin` 目标、Zig 0.17.1 和 `cargo-zigbuild` 0.25.1，最低系统版本为 macOS 11。无需完整 Apple SDK。[框架声明](../scripts/darwin)只列出工具引用的系统符号及加载路径，macOS 运行时通过系统的 Security 和 CoreFoundation 框架校验证书、访问钥匙串。GHCR 读取凭据的管理需要 [Security.tbd](../scripts/darwin/Security.framework/Security.tbd) 声明 `SecItemAdd`、`SecItemCopyMatching`、`SecItemUpdate` 和 `SecItemDelete`。Linux 仅负责链接，交叉编译时不会接触用户的钥匙串。依赖升级后若链接失败，核对实际新增的接口及最低系统版本，再更新声明。保持未解析符号导致链接失败的默认行为。

无交互读取还用到 `SecKeychainGetUserInteractionAllowed`、`SecKeychainSetUserInteractionAllowed`、`SecKeychainFindGenericPassword` 和 `SecKeychainItemFreeContent`。本机检查帮助信息无需访问任何凭据。

已安装上述工具时，可在仓库根目录用 fish 复现构建和检查。

```fish
bash scripts/build-release-tool.sh aarch64-apple-darwin
set target_dir (cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
node scripts/verify-darwin.mjs "$target_dir/aarch64-apple-darwin/release/nixcache"
```

构建后和生成发行清单前都会检查 Mach-O 可执行格式、ARM64 架构、系统库依赖和临时签名的代码页摘要。临时签名用于本机执行，不提供开发者身份认证或 Apple 公证。

## 在缓存构建中验证 Apple Silicon 工具

稳定发行前由 Linux 检查 Darwin 产物。切换调用方后，在全平台缓存构建的 Apple Silicon Runner 上按同版清单安装工具，核对工具实际启动、Darwin 配置构建及缓存验收结果。未取得 Runner 时记为待验证，不能将静态检查或其他平台成功算作 Darwin 通过。

排查启动故障时，可在 Apple Silicon 本机检出清单提交并执行以下命令，无需生产凭据。

```fish
set -l check (mktemp -d)
env RUNNER_TEMP=$check GITHUB_OUTPUT=$check/output bash actions/install/install.sh
and set -l tool (string replace "bin-path=" "" (string match "bin-path=*" <$check/output))/nixcache
and codesign --verify --strict "$tool"
and "$tool" --version
and "$tool" --help
and "$tool" proxy --help | grep -- --non-interactive
and "$tool" artifact decrypt --help | grep -- --artifact-key-file
and "$tool" report --help | grep -- --artifact-key-file
```

## 依赖更新

工作区依赖由根 `Cargo.toml` 统一关闭默认功能并声明版本，各成员显式启用所需功能。运行 `python3 test/test-workspace-deps.py` 检查清单。原生工具的构建与测试统一使用 Rust `stable`。三个发行目标通过[同一安装脚本](../scripts/install-zigbuild.sh)固定 Zig 和 `cargo-zigbuild` 的版本。后者优先使用 Python 包 `ziglang` 提供的编译器，升级时在脚本中一起核对两者。

Dependabot 检查 Cargo 和 GitHub Actions 更新。

## Release 构建

三个原生工具共用[发行构建脚本](../scripts/build-release-tool.sh)。在仓库根目录运行 `bash scripts/build-release-tool.sh <目标>`，目标可选 `x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl` 或 `aarch64-apple-darwin`。

脚本设置 `SOURCE_DATE_EPOCH=1`，让 mimalloc 诊断信息中的编译时间固定为 UTC 1970 年 1 月 1 日 00:00:01。这样只改文档或工作流时，提交时间不会改变工具内容。Zig 本地缓存按该值隔离。x86_64 任务先校验并上传正式工具，再以 `test-ghcr` 模式构建测试工具，避免切换编译环境导致原生依赖重复编译。

Darwin 链接时额外给 Zig 传入 `-s`。Zig 计算 Mach-O UUID 时会读取符号表，其中的 `N_OSO` 记录可能含有 Rust 临时目录名和目标文件修改时间。等到 Cargo 在链接后剥离符号时，UUID 已经确定。复核可复现性时，使用相同源码、工具链和目标，在两个独立的干净环境中构建，逐字节比较完整的可执行文件，保留 UUID 和签名。

[Cargo 缓存](../.github/actions/cargo-cache/action.yml)由静态检查统一保存下载的包、索引和 Git 数据库。根据[三种缓存方案的实测结果](ci-cache.md)，ARM64 发行构建和 Loom 只读下载缓存。原生单测和 x86_64 工具在保存前清除工作区成员的编译产物，Clippy 保留完整的 `target/`。

编译缓存按 runner 架构、任务和 Rust 安装步骤的 `cachekey` 分开。x86_64 工具的恢复前缀还包含 Zig 安装脚本和构建脚本的摘要。依赖版本变化时由 Cargo 判断哪些包需要重新编译。

main 和临时验证分支在任务成功后用运行编号和尝试编号保存新缓存。普通 PR 只读。CI 汇总任务确认新缓存已存在，再按 ID 清理同一分支、架构和任务下更早的缓存。临时分支读取 main 的缓存时不会删除 main 的记录。删除临时分支时按 [AGENTS.md](../AGENTS.md#验证方式) 清理剩余缓存。

根清单启用完整 LTO、单个编译单元和 `panic = "abort"`，以更长的链接时间换取较小的产物。原生工具发生 panic 时进程直接退出。Cargo 通过 `strip = "symbols"` 剥离原生工具的符号。

## 传输与验收

受控 NAR 清单的归档描述符按 `OciReadLimits.max_streamed_blob_bytes` 校验，默认上限为 16 GiB。配置和普通元数据仍使用 64 MiB 的缓冲上限。`--metadata-cache-dir` 只保存按摘要校验的不可变 OCI 清单副本。可变标签和包版本实时读取。

`--upload-journal` 指定上传请求计量文件，按 HTTP 客户端实际消费的请求体计入重试。HEAD 命中记零，缺失结束记录标记为不完整。上传量与存储净增量分开统计。候选核实延迟、复用率和实际请求见[操作手册](operations.md#构建观测)。
