Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-31

# 在终端或本机窗口输入凭据，批量解密工作流附件

设计已于 2026-12-31 确认。源码实现和验收进度见下方记录。当前用法见[操作文档](../../docs/operations.md)。设计依据见 [ADR 0040](../../docs/adr/0040-explicit-inputs.md)、[ADR 0044](../../docs/adr/0044-read-secrets-from-terminal.md) 和[终端输入验收记录](../terminal-secret-input/spec.md#comments)。

## 使用场景

- 用户在 SSH 终端打开附件密钥备份，即使标准输入接着管道，也能在控制终端隐藏输入密码。没有控制终端时及时失败，不转到远端桌面等待。
- 用户在 Linux 或 macOS 桌面上让 AI 分析 GitHub Actions 加密附件。AI 显式允许窗口并等待当前命令结束，用户直接向本机隐藏输入窗口提交备份密码。AI 无需接收密码或附件密钥。
- 同一轮构建会产生多份同名附件。用户希望一次解锁就能处理整批文件，某份损坏时仍可分析其他成功结果。

以下为调用示例。输入目录已解包，输出目录与输入目录分离。使用系统凭据库时以 `--artifact-key-stored` 替换 `--backup` 及其路径。

```fish
# SSH 交互终端
nixcache artifact decrypt receipt.enc --backup artifact-key.age --output receipt.json

# 本机桌面，由用户回答窗口，调用方等待整批处理结束
nixcache artifact decrypt --input-dir ./artifacts --output-dir ./decrypted --backup artifact-key.age --allow-dialog
```

## 交互边界

[备份密码入口](../../crates/nixcache/src/artifact/keys.rs)只在显式允许时打开窗口。SSH 可能重定向标准输入，本机 AI 也可能持有伪终端。标准输入不能决定用户能在哪里回答。

1. Linux 和 macOS 的登录、临时代理和备份密码共用原生控制终端输入。保留显式令牌管道来源。先关闭并核实回显，再提示输入。保留清理排队输入、首尾空白处理、逐次确认、信号中止和终端恢复要求。
2. 包装器从 `/dev/tty` 读取分段参数、凭据方式和故障菜单选项。原生代理自行读取一次性令牌。标准输入原样留给用户命令。需要询问却没有控制终端时停止，禁止改读管道。
3. 只有 `artifact decrypt` 和 `report` 接受 `--allow-dialog`。它允许本机窗口交互，不选择密钥来源。窗口或终端不可用、用户取消、授权失败均停止，不自动更换来源或重新选择输入方式。解密或报告不向对话、日志或命令参数交付密码或密钥。
4. `--non-interactive` 禁止整次命令询问，即使有控制终端也有效。为 `report` 补齐与 `artifact decrypt` 一致的约束，与 `--allow-dialog` 和 `--backup` 互斥。[静默读取](../../GLOSSARY.md)仅约束一次系统凭据库访问，错误仍须报告。

## 本机解密和报告

| 显式附件密钥来源 | 缺省交互方式 | 显式允许窗口 |
| --- | --- | --- |
| `--backup` | 在控制终端隐藏输入备份密码 | Linux 使用 Zenity，macOS 使用系统隐藏输入窗口 |
| `--artifact-key-stored` | macOS 静默读取，Linux 沿用 Secret Service，Ubuntu 的 SSH 配套入口见下节 | 允许系统按需授权，凭据已可用时直接读取 |
| `--artifact-key-file` | 直接读取文件 | 无窗口可用，拒绝无效的显式选项组合 |

密钥来源互斥。未指定来源时不得自动访问系统凭据库。报告选中加密内容后才取密钥，整份报告只取一次。GitHub 令牌仍独立指定。Nix 为 Linux 桌面客户端提供 Zenity，只有显式选择窗口并使用备份密码时才启动。依赖缺失或窗口不可用时明确失败。

## 系统凭据库与个人配置

- macOS 日常使用已保存凭据时默认静默读取，覆盖 `auth status`、个人代理、`list`、`metadata`、附件解密和报告等操作。需额外授权时报告失败，不能误判为凭据不存在。用户主动执行 `auth login`、`auth logout`、`artifact init-key`、`artifact import-key` 时允许系统授权，包括预查、写入、回读和删除。nixcache 不收集系统登录密码或钥匙串密码。
- Linux 普通读取保留 `secret-tool`，附件密钥初始化和导入沿用 Secret Service。要求静默而无法保证不请求桌面授权时直接失败。桌面默认行为不能作为 SSH 无交互验证的依据。
- 个人配置仓库 `nix-configs` 的同名规格负责部署脚本、Fish 包装器和 GNOME 登录密钥环。交互式 SSH 下，部署选择 `login` 或 `stored`、缓存登录或状态查询、解密或报告实际需要已保存的附件密钥时，按需在控制终端解锁。已解锁时不再询问。后台服务、非交互验证、临时令牌、文件及备份来源不触发该解锁流程。
- 代理启动时凭据授权失败，保留交互式重试、只用官方缓存或允许本地编译的选择。仅私有模式只可重试或退出。非交互、完整性故障、终端输入故障和信号中止均不得自动回源或启动用户命令。
- [覆盖日常使用、升级、远程操作的全程无弹窗目标](issues/01-no-system-prompts.md)另行处理。保留用户显式选择的本机窗口。

## 批量解密

| 模式 | 输入与输出 |
| --- | --- |
| 单文件 | 保留输入位置参数和可选的 `--output`，未指定输出时将原始字节写到标准输出 |
| 目录 | 同时指定 `--input-dir` 和 `--output-dir`，禁止混用单文件参数，明文只写入文件 |

递归选择普通 `.enc` 文件，保留相对目录，只去掉末尾的 `.enc`，不推断正文格式。构建和发布的 [`metrics.enc`](../../actions/report/collect-upload-metrics.sh) 分别输出到 `build/metrics` 和 `publish/metrics`。不跟随符号链接，不允许输入和输出目录相同或相互包含。拒绝越出目标目录或映射到无效文件名的路径。禁止覆盖已有文件。新建目录权限为 `0700`，明文文件权限为 `0600`。

1. 先检查参数和目录，枚举候选文件。没有匹配文件时明确失败，不询问密码或访问凭据库。
2. 只取得一次附件密钥。备份密码错误、取消或无法取得共用密钥时停止，不生成明文。密钥仅在本进程内复用，结束后释放，不跨命令缓存。
3. 逐份验证和解密。已存在的目标、单份密文损坏、读取和写入失败均记为对应文件失败。写入失败不留下不完整的明文，不能清理原有文件。保留成功结果，继续处理其余独立文件。
4. 有任何失败时最终返回非零退出码。本地逐项报告原因，公开 CI 仅显示允许的字段。遵循[诊断可见性](../../docs/adr/0043-error-propagation.md#诊断和处理)。

## 实施工单

| 工单 | 前置 | 验收重点 |
| --- | --- | --- |
| [02 伪终端测试和共用入口](issues/02-terminal-tests.md) | 无 | 直接运行仓库脚本，保留回显、恢复和取消断言 |
| [03 包装器控制终端](issues/03-wrapper-tty.md) | 02 | 从管道传给用户命令的字节保持不变 |
| [04 macOS 钥匙串读取](issues/04-keychain.md) | 02 | 日常读取与主动管理分别验证 |
| [05 显式选择输入窗口](issues/05-dialog.md) | 02、04 | 两平台解密和报告共用交互规则 |
| [06 目录批量解密](issues/06-batch.md) | 05 | 只取一次密钥，保护输出并汇总部分失败 |

在 `nix-configs/.scratch/credential-interaction/` 跟踪个人配置的两项配套工作。工具通用实现不硬编码实例或用户名。

## 验收与交付

Linux 和 macOS 共用 `bash test/test-e2e.sh --terminal`，保留完整测试入口。使用独立伪终端、合成输入、模拟凭据库、模拟对话框和回环服务。自动化不访问真实凭据、不要求桌面或人工点击。Linux 继续执行 CI，macOS 本机原生运行，不增加强制性的托管 macOS 作业。

各工单同时交付实现、对应测试和当前用法。验收记录分别列出 Linux、macOS、模拟窗口和实际桌面验证结果，未执行的项目明确标注。沿用[发行与使用方验证顺序](../../docs/releases.md)，本规格不代表已发行或已切换设备。

## Comments

2026-12-31 本地 [17.2.0 验证](../terminal-secret-input/spec.md#comments)使用临时适配脚本，对应新版的直接复验见下。原先考虑删除图形输入，因本机 AI 需要等待用户独立输入密码，改为显式选择。

2026-12-31 在 Apple Silicon、macOS 27.3.1 本机编译 17.3.0 的隔离工具，直接运行 `bash test/test-e2e.sh --terminal` 以及带 `--binary` 的入口均通过。验证了伪终端输入与恢复、管道保留、模拟授权、模拟窗口、报告延迟取密钥、目录解密、个人代理回环及全部 44 项包装器测试。新版未访问真实钥匙串，未进行真实窗口点击测试。本机 Clippy、错误传播和数值约束、357 项工作区测试、140 项独立 GHCR 测试、95 项 Node 测试也通过。Node 测试使用系统 Bash，避免本机 Nix Bash 在省略 HOME 时改写模拟工具的 PATH。

2026-12-31 [Linux 质量门禁与完整回环](https://github.com/ZihanType/nixcache-oci/actions/runs/52797597243)和 [Nix 接入](https://github.com/ZihanType/nixcache-oci/actions/runs/52796863702)通过。完整回环与 `--terminal` 运行同一组终端、个人代理及 44 项包装器测试。Linux 和 macOS 的隐藏输入窗口均由模拟程序验收，未在 Linux 桌面实际启动 Zenity。另在 Ubuntu 24.04 独立 D-Bus 和 GNOME 密钥环中验证了 Linux 原生工具与配置侧 SSH 解锁助手协作。全程无弹窗的后续目标仍单独跟踪。
