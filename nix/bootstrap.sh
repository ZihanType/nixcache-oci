#!/usr/bin/env bash
# 从调用方仓库发现目标。工具与脚本来自同一份已固定的发行源码。
set -euo pipefail
dir=$(cd "$(dirname "$0")" && pwd -P)
exec bash "$dir/cache-control.sh" --project "$PWD" bootstrap "$@"
