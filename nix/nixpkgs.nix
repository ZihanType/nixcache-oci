# 传统 nix-build 不需要开启 Flakes，也使用根锁文件中的提交和内容哈希。
let
  lock = builtins.fromJSON (builtins.readFile ../flake.lock);
  input = lock.nodes.${lock.root}.inputs.nixpkgs;
  inherit (lock.nodes.${input}.locked) owner repo rev narHash;
  source = builtins.fetchTarball {
    url = "https://github.com/${owner}/${repo}/archive/${rev}.tar.gz";
    sha256 = narHash;
  };
in
import source { }
