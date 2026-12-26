#!/usr/bin/env bash
# 启动临时代理并执行调用方提供的命令。工具与脚本来自同一份已固定的发行源码。
set -euo pipefail
dir=$(cd "$(dirname "$0")" && pwd -P)
exec bash "$dir/cache-control.sh" exec-temporary "$@"
