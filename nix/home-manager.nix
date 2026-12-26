# 使用方负责授权用户和公钥。模块只管理当前用户的客户端配置、命令和服务。
{
  config,
  lib,
  pkgs,
  ...
}:
let
  policy = config.services.nixcache;
  inherit (policy) repo upstream;
  tool = policy.package;
  port = toString policy.port;
  home = config.home.homeDirectory;
  linux = pkgs.stdenv.hostPlatform.isLinux;
  directory = if policy.directory != null then policy.directory else "${home}/.cache";
  netrc = "${home}/.cache/nixcache-proxy/${lib.toLower repo}/local-${port}.netrc";
  url = "http://127.0.0.1:${port}";
  run = pkgs.writeShellScript "nixcache-serve" ''
    set -eu
    ${lib.optionalString linux "export PATH=${lib.makeBinPath [ pkgs.libsecret ]}:$PATH"}
    set -- ${lib.getExe tool} proxy --personal --repo ${lib.escapeShellArg repo} --port ${port} --upstream ${
      lib.escapeShellArg (if policy.allowUpstream then upstream else "")
    }
    ${lib.optionalString policy.requireTmpfs ''
      # 用户登录可能早于系统挂载完成。此时绝不在普通目录中写入归档。
      target=$(cd ${lib.escapeShellArg directory} && pwd -P) || exec "$@" --segments memory
      if ! ${
        if linux then
          "${pkgs.util-linux}/bin/findmnt --mountpoint \"$target\" --types tmpfs --noheadings >/dev/null"
        else
          "/sbin/mount | ${pkgs.gnugrep}/bin/grep -Fq \" on $target (tmpfs\""
      }; then
        echo '内存盘未就绪，本次仅使用进程内存' >&2
        exec "$@" --segments memory
      fi
    ''}
    exec "$@" --segments ${policy.segments} ${
      lib.optionalString (policy.segments == "disk") (
        lib.escapeShellArgs [
          "--partial-dir"
          directory
          "--disk-limit-mib"
          (toString policy.limitMiB)
          "--partial-ttl-hours"
          (toString policy.ttlHours)
        ]
      )
    }
  '';
  # 日常构建入口无需读取工作区。公开参数随代次固定，令牌和本地口令不进 store。
  profile = pkgs.writeText "nixcache-profile" (
    lib.concatStringsSep "\n" [
      repo
      policy.publicKey
      upstream
      port
      (toString policy.bootstrapPort)
    ]
  );
  check = pkgs.writeShellScript "nixcache-before-build" ''
    set -eu
    state=$(${lib.getExe pkgs.curl} --disable --noproxy '*' --max-time 3 -fsS --netrc-file ${lib.escapeShellArg netrc} ${url}/_status)
    [[ "$state" == *'"remote_connected":true'* ]] || { echo '私有缓存连接中断，停止本地构建' >&2; exit 1; }
  '';
  control = pkgs.writeShellScript "nix-cache-control" ''
    export PATH=${lib.makeBinPath [ pkgs.curl ]}:$PATH
    export NIXCACHE_REAL_NIX=${lib.getExe policy.nixPackage}
    export NIXCACHE_BUILD_CHECK=${check}
    exec ${pkgs.bash}/bin/bash ${./cache-control.sh} --profile-file ${profile} "$@"
  '';
  guardedNix = pkgs.writeShellScriptBin "nix" ''
    exec ${control} --nix "$@"
  '';
in
{
  options.services.nixcache = {
    enable = lib.mkEnableOption "当前用户的 Nix 二进制缓存代理";
    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix { };
    };
    nixPackage = lib.mkOption {
      type = lib.types.package;
      default = pkgs.nix;
    };
    repo = lib.mkOption {
      type = lib.types.strMatching "[A-Za-z0-9-]+/[A-Za-z0-9_.-]+";
      description = "具有读取权限的 owner/repo。";
    };
    publicKey = lib.mkOption {
      type = lib.types.singleLineStr;
      description = "由使用方核对的缓存签名公钥。";
    };
    port = lib.mkOption {
      type = lib.types.port;
      default = 37515;
      description = "回环监听端口。";
    };
    bootstrapPort = lib.mkOption {
      type = lib.types.port;
      default = 37516;
      description = "同时运行引导代理时使用的临时端口。";
    };
    upstream = lib.mkOption {
      type = lib.types.strMatching "https://[^[:space:]]+";
      default = "https://cache.nixos.org";
    };
    wrapNix = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "调用构建和开发命令前检查代理并询问故障处理方式。";
    };
    control = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      description = "供使用方组合实例切换命令的受控入口。";
    };
    segments = lib.mkOption {
      type = lib.types.enum [
        "disk"
        "memory"
      ];
      default = "memory";
    };
    directory = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
    };
    # 磁盘上限是所有未完成下载共用的 5 GiB，闲置一天后可以回收。
    limitMiB = lib.mkOption {
      type = lib.types.ints.positive;
      default = 5120;
    };
    ttlHours = lib.mkOption {
      type = lib.types.ints.positive;
      default = 24;
    };
    requireTmpfs = lib.mkOption {
      type = lib.types.bool;
      default = false;
    };
    allowUpstream = lib.mkOption {
      type = lib.types.bool;
      default = true;
    };
  };
  config = lib.mkIf policy.enable (
    lib.mkMerge [
      {
        assertions = [
          {
            assertion = policy.port != policy.bootstrapPort;
            message = "引导与常驻端口不能相同。";
          }
          {
            assertion = lib.hasPrefix "/" directory;
            message = "分段目录必须是绝对路径。";
          }
          {
            assertion = !policy.requireTmpfs || policy.segments == "disk";
            message = "内存盘挂载检查只适用于目录模式。";
          }
        ];
        services.nixcache.control = control;
        home.packages = [ tool ] ++ lib.optional linux pkgs.libsecret;
        # 不改动宿主 daemon 的替代源。系统的 trusted-users 由宿主自行维护。
        xdg.configFile."nix/nix.conf".text = ''
          substituters = ${url}
          netrc-file = ${netrc}
          extra-trusted-public-keys = ${policy.publicKey}
        '';
        home.sessionPath = lib.optional policy.wrapNix "${guardedNix}/bin";
        programs.fish.functions = lib.mkIf config.programs.fish.enable {
          nix = lib.mkIf policy.wrapNix { body = "${guardedNix}/bin/nix $argv"; };
          nix_cache_clean.body = "${lib.getExe tool} cache clean --repo ${lib.escapeShellArg repo}";
          nix_cache_auth.body = "${lib.getExe tool} auth $argv --repo ${lib.escapeShellArg repo}";
        };
      }
      (lib.mkIf linux {
        systemd.user.services.nixcache = {
          Unit = {
            Description = "本地 Nix 缓存读取代理";
            # 凭据库可能在桌面登录后才解锁，允许持续重试。
            StartLimitIntervalSec = 0;
          };
          Service = {
            ExecStart = toString run;
            Restart = "on-failure";
            RestartSec = 15;
            UMask = "0077";
          };
          Install.WantedBy = [ "default.target" ];
        };
      })
      (lib.mkIf (!linux) {
        launchd.agents.nixcache = {
          enable = true;
          config = {
            ProgramArguments = [ (toString run) ];
            RunAtLoad = true;
            KeepAlive.SuccessfulExit = false;
            ThrottleInterval = 15;
          };
        };
      })
    ]
  );
}
