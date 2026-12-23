#!/usr/bin/env bash
# 原始输出可能含私有提交、构建路径或服务端错误。只允许经过校验的进度进入公开日志。
set -euo pipefail
umask 077
stage=$1
shift
: "${RUNNER_TEMP:?}"
nixcache artifact check-key
log=$(mktemp "$RUNNER_TEMP/nixcache-private.XXXXXX")
progress=$(mktemp "$RUNNER_TEMP/nixcache-progress.XXXXXX")
trap 'rm -f "$log" "$progress"' EXIT
status=0
env -u NIXCACHE_ARTIFACT_KEY -u GITHUB_STEP_SUMMARY NIXCACHE_PROGRESS_FILE="$progress" "$@" >"$log" 2>&1 || status=$?
node "$(dirname "$0")/progress.mjs" "$progress" || echo '::warning::部分阶段计时不可用'
if (( status )); then
  printf '::error::%s 阶段失败，请查看加密诊断。\n' "$stage"
  nixcache artifact seal diagnostic "$log" "$RUNNER_TEMP/$stage-diagnostic.enc"
fi
exit "$status"
