#!/usr/bin/env bash
# 验证按清单下载、校验和复用工具，安装全程不允许调用 Nix。
set -euo pipefail
project_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
node --test "$project_dir/test/installer.test.mjs"
