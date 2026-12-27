#!/usr/bin/env bash
# 只接受调用方已校验的构建轮次，从当前运行下载原件并核对冻结记录。
set -euo pipefail
umask 077
cd "$RUNNER_TEMP"
if ! gh run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" \
  --name "nixcache-snapshot-attempt-$ROUND" --dir "$RUNNER_TEMP" >/dev/null 2>&1; then
  echo '::error::无法恢复原验收附件，请重新构建。' >&2
  exit 1
fi
nixcache snapshot restore --input snapshot.enc --round "$ROUND"
