#!/usr/bin/env bash
# 部署和测试要绕过常驻代理。包装器显式给出路径，未安装时使用 Nix 工具套件。
set -euo pipefail
current=$(type -P nix)
if native=$("$current" --nixcache-native-path 2>/dev/null); then
  if [[ "$native" -ef "$current" ]]; then
    echo '包装器不能把自身作为原生 Nix' >&2
    exit 1
  fi
elif store=$(type -P nix-store) && [[ -x ${store%/*}/nix ]]; then
  # 首次切换时 PATH 可能仍由上一个系统代次管理，nix-store 不经过缓存包装器。
  native=${store%/*}/nix
else
  native=$current
fi
if [[ $native != /*/nix || ! -f $native || ! -x $native ]]; then
  echo '无法取得原生 Nix 的可执行文件绝对路径' >&2
  exit 1
fi
printf '%s\n' "$native"
