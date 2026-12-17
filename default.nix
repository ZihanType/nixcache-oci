{ pkgs ? import ./nix/nixpkgs.nix }:

let
  # 两种入口使用相同的 Cargo 工作区，避免把本地账号缓存等文件放入 Nix store。
  fs = pkgs.lib.fileset;
  localWorkerFiles = fs.unions (map fs.maybeMissing [
    ./crates/nixcache-worker/.wrangler
    ./crates/nixcache-worker/wrangler.toml
    ./crates/nixcache-worker/build
    ./crates/nixcache-worker/node_modules
  ]);
  src = fs.toSource {
    root = ./.;
    fileset = fs.unions [
      ./Cargo.toml
      ./Cargo.lock
      (fs.difference ./crates localWorkerFiles)
      ./test/sharding_scale
    ];
  };
  packages = {
    cache-proxy = pkgs.rustPlatform.buildRustPackage {
      pname = "nixcache-proxy";
      version = "0.1.0";
      inherit src;
      cargoLock = {
        lockFile = ./Cargo.lock;
      };
      buildAndTestSubdir = "crates/nixcache-proxy";
      preBuild = ''
        export HOME=$(mktemp -d)
      '';
      # TLS 与压缩依赖使用 Nix 声明的系统库，满足构建脚本的 pkg-config 查询。
      nativeBuildInputs = [ pkgs.pkg-config ];
      buildInputs = [ pkgs.aws-lc pkgs.zstd ];
      nativeCheckInputs = [ pkgs.cacert ];
      SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
    };

    cache-builder = pkgs.rustPlatform.buildRustPackage {
      pname = "nixcache-builder";
      version = "0.1.0";
      inherit src;
      cargoLock = {
        lockFile = ./Cargo.lock;
      };
      buildAndTestSubdir = "crates/nixcache-builder";
      preBuild = ''
        export HOME=$(mktemp -d)
      '';
      # TLS 与压缩依赖使用 Nix 声明的系统库，满足构建脚本的 pkg-config 查询。
      nativeBuildInputs = [ pkgs.pkg-config ];
      buildInputs = [ pkgs.aws-lc pkgs.zstd ];
      nativeCheckInputs = [ pkgs.cacert ];
      SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
      postInstall = ''
        ln -s ${packages.cache-proxy}/bin/nixcache-proxy $out/bin/nixcache-proxy
      '';
    };

    cache-proxy-bin = import ./nix/binary.nix { inherit pkgs; pname = "nixcache-proxy"; };
    cache-builder-bin = import ./nix/binary.nix { inherit pkgs; pname = "nixcache-builder"; };
  };
in
{
  # Legacy & top-level package shortcuts for convenience
  inherit (packages) cache-proxy cache-builder cache-proxy-bin cache-builder-bin;

  # Align with flake output structure
  inherit packages;

  apps = {
    cache-proxy = {
      type = "app";
      program = "${packages.cache-proxy}/bin/nixcache-proxy";
      meta.description = "启动基于 GHCR 的 Nix 二进制缓存代理";
    };
    cache-builder = {
      type = "app";
      program = "${packages.cache-builder}/bin/nixcache-builder";
      meta.description = "构建 Nix 软件包并管理 GHCR 缓存";
    };
    cache-proxy-bin = {
      type = "app";
      program = "${packages.cache-proxy-bin}/bin/nixcache-proxy";
      meta.description = "启动预编译的 Nix 二进制缓存代理";
    };
    cache-builder-bin = {
      type = "app";
      program = "${packages.cache-builder-bin}/bin/nixcache-builder";
      meta.description = "运行预编译的 Nix 构建和缓存管理工具";
    };
  };

  nixosModules = {
    default = import ./nix/module.nix;
  };

  tests = import ./nix/tests { inherit pkgs; };
  checks = import ./nix/tests { inherit pkgs; };
}
