#!/usr/bin/env bash
# 验证直接下载、内容校验和版本优先级，默认安装全程不允许调用 Nix。
set -euo pipefail
project_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
node --test "$project_dir/test/installer.test.mjs"
