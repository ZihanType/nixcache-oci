#!/usr/bin/env bash
# Home Manager 只为当前项目的个人读取命令提供一组配套的配置。
set -euo pipefail
tool=$1 control=$2 repo=$3 public_key=$4
shift 4
case ${1:-} in
  exec|exec-temporary) exec "$control" "$@" ;;
  -h|--help)
    "$tool" --help
    echo '个人模式为 auth login/status、list 和 metadata 提供本仓配置。'
    echo '指定 --repo 时请一并提供 --public-key，查询还需显式指定 GitHub 令牌来源。'
    exec "$control" exec-temporary --help ;;
  auth)
    case ${2:-} in
      login|status) ;;
      *) exec "$tool" "$@" ;;
    esac ;;
  list|metadata) ;;
  *) exec "$tool" "$@" ;;
esac

# 显式切换仓库时由原生程序校验全部输入，不能沿用当前项目的信任配置或凭据。
key=yes stored=yes
for arg in "$@"; do
  case "$arg" in
    --repo|--repo=*) exec "$tool" "$@" ;;
    --public-key|--public-key=*) key=no ;;
    --github-token-*) stored=no ;;
  esac
done
set -- "$@" --repo "$repo"
if [[ $key == yes ]]; then set -- "$@" --public-key "$public_key"; fi
if [[ $1 != auth && $stored == yes ]]; then set -- "$@" --github-token-stored; fi
exec "$tool" "$@"
