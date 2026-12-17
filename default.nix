{ pkgs ? import ./nix/nixpkgs.nix }:

let
  # nixpkgs 移除指定工具链时，同步升级这里和 CI 的 Rust 版本。
  rustPackages = pkgs.rustPackages_1_100;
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
  tool = rustPackages.rustPlatform.buildRustPackage {
    inherit src;
    pname = "nixcache";
    version = (builtins.fromTOML (builtins.readFile ./crates/nixcache/Cargo.toml)).package.version;
    cargoLock.lockFile = ./Cargo.lock;
    buildAndTestSubdir = "crates/nixcache";
    preBuild = ''
      export HOME=$(mktemp -d)
    '';
    # nixpkgs 关闭 Cargo 的 strip，由 stdenv 在打包时剥离原生工具的符号。
    stripAllList = [ "bin" ];
    stripAllFlags = [ "--strip-all" ];
    # TLS 与压缩依赖使用 Nix 声明的系统库，满足构建脚本的 pkg-config 查询。
    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = [ pkgs.aws-lc pkgs.zstd ];
    nativeCheckInputs = [ pkgs.cacert ];
    SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
  };
  packages = {
    nixcache = tool;
    # 主版本切换前没有新格式的发行产物，不把旧工具伪装成新版。
    nixcache-bin = if (builtins.fromJSON (builtins.readFile ./nix/binaries.json)) ? nixcache
      then import ./nix/binary.nix { inherit pkgs; }
      else builtins.trace "尚未发布 nixcache 单文件工具，暂从当前源码构建" tool;
  };
in
{
  rustVersion = rustPackages.rustc.version;
  inherit (packages) nixcache nixcache-bin;
  inherit packages;
  apps = builtins.mapAttrs (_: package: {
    type = "app";
    program = "${package}/bin/nixcache";
    meta.description = "管理 GHCR 上的 Nix 二进制缓存";
  }) packages;

  nixosModules = {
    default = import ./nix/module.nix;
  };

  tests = import ./nix/tests { inherit pkgs; };
  checks = import ./nix/tests { inherit pkgs; };
}
