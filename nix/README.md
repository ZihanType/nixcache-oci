# 在 Nix 项目中接入本地缓存

将 `nixcache-oci.url = "github:ZihanType/nixcache-oci/v8.0.0";` 加入项目的 Flake 输入。此输入不引入第二套 nixpkgs。可以用 `pkgs.callPackage inputs.nixcache-oci.lib.package { }` 安装单文件工具，也可以使用 `overlays.default`。包使用同版发行清单，按目标平台选择二进制并校验 SHA-256。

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

宿主管理员需要把该用户加入 Nix 的 `trusted-users`，保证 daemon 接受用户指定的代理和 netrc。受信任用户具有接近 root 的权限。避免信任所有用户。模块为当前用户写入 `nix/nix.conf`，只使用本地替代源。Linux 使用 systemd 用户服务和 Secret Service，macOS 使用 launchd 用户代理和钥匙串。激活后执行 `nixcache auth login --repo owner/repository`，凭据更新后服务会重启。详细命令见[个人设备](../docs/operations.md#个人设备)。

在设置了用户会话 PATH 的环境里，`nix build`、`nix develop` 等命令先核对私有索引与公钥。代理不可用时停止，交互用户可重试、只使用官方缓存或同时允许本地编译。无交互终端时退出。正在运行的任务无法由构建前钩子撤回。直接调用原生程序的绝对路径会绕过包装。设置 `wrapNix = false;` 可只启用服务和用户配置。

日常服务选择 `segments = "disk";` 时，可以用 `directory` 指定绝对路径，默认使用用户缓存目录。若要求该路径必须已挂载 tmpfs，设置 `requireTmpfs = true;`。未挂载时仅使用进程内存。未完成分段合计上限 `limitMiB` 默认为 5120，闲置时间 `ttlHours` 默认为 24。设置 `allowUpstream = false;` 关闭缺包回源。手动执行 `nixcache cache clean --repo owner/repository` 可删除该仓库的闲置下载残片。

## 首次部署与切换

引导脚本独立于 Home Manager，要求已安装支持 flakes 的 Nix、Bash、curl 和 sudo。可在项目根目录执行 `bash /工具源码/nix/bootstrap.sh --list` 和 `bash /工具源码/nix/bootstrap.sh`，也可传入 `--project /项目目录`。不指定默认实例或分段模式。选择 `--segments disk` 时同时传入 `--partial-dir` 和 `--disk-limit-mib`。用 `--credentials stored` 读取已有凭据，`login` 验证后保存，`temporary` 只通过匿名管道临时传入。可用 `--binary` 提供符合清单的本地程序。

调用方在自己的 `nixcache.nix` 中声明 `repo`、`publicKey`、`upstream`、`port` 和 `bootstrapPort`，与用户服务共用。默认沿用脚本所在发行版的清单。项目可以通过 `release` 提供独立固定的同格式清单。只对可信项目执行部署。

项目在 `bootstrapTargets` 输出中按注册名提供以下字段，脚本不识别任何特定机器名。新增实例时由项目现有的实例注册表生成目标。

| 字段 | 用途 |
| --- | --- |
| system | 目标 Nix 平台 |
| build | 相对项目的 Flake 构建属性路径 |
| outputName | 交给切换工具的原生配置名 |
| switchApp | 用于切换的项目应用及同名包 |
| switchArgs | 传给切换工具的参数列表，脚本追加 `--flake path:项目目录#配置名` |

日常切换时可在 Home Manager 中用 `config.services.nixcache.control` 组合项目命令，传入 `--project`、`--instance` 和 `switch` 或 `build`。只从私有缓存替代时追加 `--private-only`。默认回环端口分别为 37515 和 37516，代理只接受本地随机口令，服务使用的 GHCR 令牌不会传给 Nix。
