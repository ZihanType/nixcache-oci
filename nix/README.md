# 在 Nix 项目中接入本地缓存

将 Flake 输入固定到与工作流相同的完整稳定发行标签。安装程序会核对清单、版本和下载摘要。真实发行清单生成前可在工具源码根目录先用 `cargo build --locked -p nixcache` 构建，再用 `python3 nix/tests/cache-control.py` 和 `bash test/test-e2e.sh --personal` 验证包装器与代理。两者都使用模拟凭据。

部署时将同版发行标签的 `github:ZihanType/nixcache-oci/<发行标签>` 加入项目的 Flake 输入，命名为 `nixcache-oci`。此输入不引入第二套 nixpkgs。可以用 `pkgs.callPackage inputs.nixcache-oci.lib.package { }` 安装单文件工具，也可以使用 `overlays.default`。包使用同版发行清单，按目标平台选择二进制并校验 SHA-256。

## Home Manager

在用户模块中导入模块，传入仓库与已经核对的缓存签名公钥。

```nix
{
  imports = [ inputs.nixcache-oci.homeManagerModules.default ];
  services.nixcache = {
    enable = true;
    repo = "owner/repository";
    publicKey = "签名密钥名:公钥内容";
    segments = "memory";
  };
}
```

宿主管理员需要把该用户加入 Nix 的 `trusted-users`，保证 daemon 接受用户指定的代理和 netrc。受信任用户具有接近 root 的权限。避免信任所有用户。模块为当前用户写入 `nix/nix.conf`，只使用本地替代源。Linux 使用 systemd 用户服务和 Secret Service，macOS 使用 launchd 用户代理和钥匙串。激活后执行 `nixcache auth login`，在隐藏提示中输入本机的只读 PAT。凭据更新后服务会重启。

Home Manager 将声明的仓库和公钥一起传给常驻代理、临时代理、`auth login` 和 `auth status`。日常的 `list` 与 `metadata` 也使用这组配置，默认通过 `--github-token-stored` 读取系统凭据库。指定其他凭据来源时只使用所选来源。临时代理的凭据方式另行指定。

```fish
nixcache auth status --non-interactive
nixcache list --limit 10
nixcache metadata
```

只要写出 `--repo`，即使与配置相同，也要自行传入配套公钥和该命令需要的凭据来源。例如查询另一个仓库时运行 `nixcache metadata --repo other/project --public-key "$other_key" --github-token-file "$token_file"`。管理命令、手动启动的 `proxy` 和附件命令按原样转交原生程序。原生程序的参数见[个人设备](../docs/operations.md#个人设备)。

在设置了用户会话 PATH 的环境里，`nix build`、`nix develop` 等命令先核对私有索引与公钥。代理不可用时停止，交互用户可重试、只使用官方缓存或同时允许本地编译。无交互终端时退出。正在运行的任务无法由构建前钩子撤回。直接调用原生程序的绝对路径会绕过包装。设置 `wrapNix = false;` 可只启用服务和用户配置。

日常服务必须明确指定 `segments`。内存模式使用 `"memory"`，不接受目录参数。目录模式使用 `"disk"`，以下四项均为必填项。

| 选项 | 含义 |
| --- | --- |
| `directory` | 分段目录的绝对路径 |
| `requireTmpfs` | 为 `true` 时检查内存盘挂载，未挂载时仅用进程内存。普通目录填写 `false` |
| `limitMiB` | 所有未完成归档的共享上限，单位 MiB |
| `ttlHours` | 闲置残片的保留小时数 |

配额与保留小时数都必须是 1 到 4294967295 的整数。设置 `allowUpstream = false;` 关闭缺包回源。手动执行 `nixcache cache clean --repo owner/repository` 可删除该仓库的闲置下载残片。

常驻代理将故障记录保存在 `$XDG_STATE_HOME/nixcache-proxy/<所有者>/<仓库>/diagnostics/`，默认状态目录为 `~/.local/state`。按仓库保留最近七天、最多 10 MiB 的安全字段，详见[故障记录约定](../docs/adr/0046-retain-local-proxy-failures.md)。

## 在缓存环境中执行命令

原生工具提供 `exec` 和 `exec-temporary`。Home Manager 把仓库、公钥、上游、端口和原生 Nix 路径传给这两个 Rust 命令。可用 `lib.getExe config.services.nixcache.client` 在 Nix 模块中取得该入口的绝对路径。

```fish
nixcache exec -- nix build "path:.#default"
nixcache exec --private-only -- bash ./build.sh
nixcache exec-temporary --segments memory --credentials stored -- nix build "path:.#default"
```

`exec` 使用常驻代理，`exec-temporary` 启动临时代理并在命令结束后关闭它。两者只处理 `--` 前的缓存参数。后面的命令按原始参数执行，子进程通过 `NIX_CONFIG` 使用选定的缓存。直接使用原生工具时传入 `--repo`、`--public-key`、`--upstream`、`--service-port` 和 `--native-nix`，临时代理还需 `--temporary-port`。

工具自身失败返回 1。受托命令失败时保留其退出码或原终止信号，代理故障和收尾错误另行报告。只有命令已经失败、缓存发生可恢复的故障且操作者明确选择继续时，才会重新执行命令。交互命令成功后遇到一般读取中断只告警，不重放。完整性故障、严格模式无法核实读取及要求接管的常驻服务未就绪会标明命令已成功、检查失败。具体原因和传播位置写入本机标准错误，可用 `--diagnostic-output` 指定尚不存在的私有诊断文件。

- `--private-only` 限制代理只查私有源，故障时只允许重试或退出。
- `--non-interactive` 禁止授权提示和故障菜单。临时代理必须指定 `--credentials stored`，无法保证静默读取时停止。常驻模式只检查已有服务。配合 `--sudo` 时使用 `sudo -n`。自行启动的命令需另行禁用交互。
- `--snapshot-digest sha256:…` 仅用于 `exec-temporary`，要求新代理固定生产清单并在命令前后核对摘要。验证私有缓存时同时指定 `--private-only --non-interactive`，用独立空 Store 接收产物。
- `--sudo` 只提升命令及预取操作的权限，代理与凭据操作仍由当前用户执行。仅用于受信任的命令。
- `--require 构建目标` 可重复指定。在故障时选择仅从官方缓存复制，工具会先确认所列的 Nix 输出闭包完整，缺失则停止。构建限制适用于继承配置的 Nix 调用，其他程序自行管理其操作。
- `--wait-for-service` 仅用于 `exec-temporary`，要求命令成功后验证常驻代理，适用于命令本身会安装并启动服务的情况。

通过 SSH 核验部署时，只用 `exec-temporary --segments memory --credentials stored --non-interactive --private-only --snapshot-digest "$digest"` 启动本次专用代理。不要在这一步激活或重启可能请求授权的常驻服务，也不要加 `--wait-for-service`。若凭据不可用，停止本机验证和后续清理，在本机交互会话处理授权后再继续。

## 从源码运行临时代理

已有支持 flakes 的 Nix、Bash 和 curl 时，可从固定版本的工具源码直接运行。使用方提供可信 Nix 文件，其中包含 `repo`、`publicKey`、`upstream`、`port` 和 `temporaryPort`。两个回环端口必须不同。入口不读取项目的 flake 输出。

```fish
bash nix/exec-temporary.sh --config "$cache_config" --segments memory --credentials temporary -- nix build "path:.#default"
```

分段和凭据方式必须明确选择。分段参数、凭据选择、故障重试和回源菜单都从 `/dev/tty` 读取，标准输入留给用户命令。通过 SSH 交互时需分配控制终端。没有控制终端且需要回答时立即停止。选择 `--segments disk` 时同时指定 `--partial-dir` 绝对路径、`--disk-limit-mib` 总上限和 `--partial-ttl-hours` 闲置保留小时数。

交互提示与 `nixcache --help` 都说明三种凭据方式。

- `stored` 读取系统凭据库中已有的 PAT，保留现有代理会话。
- `login` 隐藏输入 PAT，验证后写入系统凭据库，并撤销旧代理会话，可能中断其他下载。
- `temporary` 由代理从控制终端隐藏读取本次使用的 PAT，不保存。常驻代理仍需单独配置凭据。

登录和临时令牌都在确认关闭回显后提示输入，去掉令牌首尾空白。输入期间按 Ctrl+C 取消或终端故障会退出整个命令，不进入故障菜单。临时代理与命令控制器在同一进程内。输入结束后才开始计算两分钟启动超时。只有独占端口、核实读取权限和生产索引并取得本次会话后，工具才会启动受托命令。

源码入口调用 `bash nix/native-nix.sh` 获取原生 Nix 路径。它先查询包装器的 `nix --nixcache-native-path`，普通安装使用 `nix-store` 同目录的 Nix 或 PATH 中的 Nix。部署脚本需要提权时，执行一次查询，将同一绝对路径传给 `--native-nix` 和 `--` 后面的命令，确保预取与部署使用同一个程序。

```fish
set -l native_nix (bash nix/native-nix.sh)
and bash nix/exec-temporary.sh --config "$cache_config" --native-nix "$native_nix" --segments memory --credentials stored --sudo -- "$native_nix" build "path:.#default"
```

源码入口按本机平台和发行清单的 SHA-256 定位 Nix store 中的固定输出。若已回收该文件，继续检查已安装的包装器通过 `nix --nixcache-tool-path` 提供的原生程序和 PATH 上的单文件程序。没有匹配版本时才下载。显式指定 `--binary` 时只检查指定文件。所有来源都要在执行前校验临时副本。引导程序把同一份发行件作为可执行文件加入 Nix store，复查摘要并清理临时文件后直接执行原生入口。

端口冲突时不会使用旧会话。`login` 成功后，同一次调用内的重试直接读取已保存的凭据。`temporary` 每次重试都重新提示。
