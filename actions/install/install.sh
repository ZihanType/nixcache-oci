#!/usr/bin/env bash
set -euo pipefail

# 各个 Action 共用此入口。只查找 PATH 里的可执行文件，交给安装器校验后再使用。
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
existing="$(type -P nixcache || true)"
exec node "$script_dir/install-binaries.mjs" "$existing"
