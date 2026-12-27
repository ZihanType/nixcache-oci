# 使用方负责授权用户和公钥。模块只管理当前用户的客户端配置、命令和服务。
{
  config,
  options,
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
  disk = policy.segments == "disk";
  # 目录模式与原生参数共用 NonZeroU32 的上下界。
  nonZeroU32 = lib.types.ints.between 1 4294967295;
  directoryFields = [
    "directory"
    "requireTmpfs"
    "limitMiB"
    "ttlHours"
  ];
  netrc = "${home}/.cache/nixcache-proxy/${lib.toLower repo}/local-${port}.netrc";
  url = "http://127.0.0.1:${port}";
  run = pkgs.writeShellScript "nixcache-serve" ''
    set -eu
    ${lib.optionalString linux "export PATH=${lib.makeBinPath [ pkgs.libsecret ]}:$PATH"}
    export NIXCACHE_METADATA_URL=${lib.escapeShellArg policy.metadataUrl}
    set -- ${lib.getExe tool} proxy --personal --trusted-key ${lib.escapeShellArg policy.publicKey} --repo ${lib.escapeShellArg repo} --port ${port} --upstream ${
      lib.escapeShellArg (if policy.allowUpstream then upstream else "")
    }
    ${lib.optionalString (disk && policy.requireTmpfs) ''
      # 用户登录可能早于系统挂载完成。此时绝不在普通目录中写入归档。
      target=$(cd ${lib.escapeShellArg policy.directory} && pwd -P) || exec "$@" --segments memory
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
      lib.optionalString disk (
        lib.escapeShellArgs [
          "--partial-dir"
          policy.directory
          "--disk-limit-mib"
          (toString policy.limitMiB)
          "--partial-ttl-hours"
          (toString policy.ttlHours)
        ]
      )
    }
  '';
  # 日常命令无需读取工作区。公开参数随代次固定，令牌和本地口令不进 store。
  profile = pkgs.writeText "nixcache-profile" (
    lib.concatStringsSep "\n" [
      repo
      policy.publicKey
      upstream
      port
      (toString policy.temporaryPort)
      policy.metadataUrl
    ]
  );
  control = pkgs.writeShellScript "nix-cache-control" ''
    # 子命令直接使用原生 Nix，防止再次进入同一包装器并重置本次故障选择。
    export PATH=${
      lib.makeBinPath [
        policy.nixPackage
        pkgs.curl
      ]
    }:$PATH
    export NIXCACHE_MANIFEST=${../release-manifest.json}
    export NIXCACHE_HOOK_SOURCE=${./before-build.sh}
    export NIXCACHE_LOCAL_BINARY=${lib.getExe tool}
    export NIXCACHE_REAL_NIX=${lib.getExe policy.nixPackage}
    exec ${pkgs.bash}/bin/bash ${./cache-control.sh} --profile-file ${profile} "$@"
  '';
  client = pkgs.writeShellScriptBin "nixcache" ''
    export NIXCACHE_METADATA_URL=${lib.escapeShellArg policy.metadataUrl}
    export NIXCACHE_PUBLIC_KEY=${lib.escapeShellArg policy.publicKey}
    case "''${1:-}" in
      exec|exec-temporary) exec ${control} "$@" ;;
      -h|--help)
        ${lib.getExe tool} --help
        exec ${control} --help ;;
      *) exec ${lib.getExe tool} "$@" ;;
    esac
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
    metadataUrl = lib.mkOption {
      type = lib.types.strMatching "https://[^/?#[:space:]]+/?";
      description = "提供生产索引的 Worker 地址。";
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
    temporaryPort = lib.mkOption {
      type = lib.types.port;
      default = 37516;
      description = "同时运行临时代理时使用的端口。";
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
    client = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      description = "带有 exec 和 exec-temporary 子命令的用户端程序。";
    };
    segments = lib.mkOption {
      type = lib.types.enum [
        "disk"
        "memory"
      ];
      description = "显式选择内存或目录模式。";
    };
    directory = lib.mkOption {
      type = lib.types.addCheck lib.types.str (lib.hasPrefix "/");
      description = "目录模式必填的绝对路径。";
    };
    limitMiB = lib.mkOption {
      type = nonZeroU32;
      description = "目录模式下所有未完成归档共享的配额，单位 MiB。";
    };
    ttlHours = lib.mkOption {
      type = nonZeroU32;
      description = "目录模式下闲置残片的保留时间，单位小时。";
    };
    requireTmpfs = lib.mkOption {
      type = lib.types.bool;
      description = "目录模式是否要求挂载内存盘。";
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
            assertion = policy.port != policy.temporaryPort;
            message = "临时代理与常驻代理的端口不能相同。";
          }
          {
            assertion = lib.all (field: options.services.nixcache.${field}.isDefined == disk) directoryFields;
            message = "目录模式必须提供 directory、requireTmpfs、limitMiB 和 ttlHours，内存模式不接受这些参数。";
          }
        ];
        services.nixcache.client = client;
        home.packages = [ client ] ++ lib.optional linux pkgs.libsecret;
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
          nix_cache_auth.body = "${lib.getExe client} auth $argv --repo ${lib.escapeShellArg repo}";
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
