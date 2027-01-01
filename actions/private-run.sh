#!/usr/bin/env bash
# 公开告警使用独立描述符。混合了外部原文的 stdout 和 stderr 只能交由工具密封。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/runtime.sh"

private_run() (
  stage=$1
  shift
  run_context
  : "${RUNNER_TEMP:?}"
  protected_command artifact check-key || exit 1
  if ! work=$(mktemp -d "$RUNNER_TEMP/nixcache-private.XXXXXX"); then
    echo '::warning::无法创建附带诊断目录。' >&2
    (unset GITHUB_STEP_SUMMARY; "$@" --warning-output /dev/fd/6) 6>&2 >/dev/null 2>&1
    exit $?
  fi
  trap 'rm -rf "$work"' EXIT
  status=0
  args=(--stage "$stage" --trace "$work/trace" --output "$work/diagnostic.enc")
  if [[ "$stage" == capture ]]; then
    context+=(--system "${SYSTEM:?}" --input-id-file "${INPUT_ID_FILE:?}")
    args+=(--build-session "${BUILD_SESSION:?}" --proxy-directory "$RUNNER_TEMP")
  fi
  (unset GITHUB_STEP_SUMMARY; "$@" --progress-file "$work/progress" --warning-output /dev/fd/6 --diagnostic-output "$work/trace") \
    6>&2 >"$work/log" 2>&1 || status=$?
  if [[ -s "$work/progress" ]]; then
    node "${BASH_SOURCE[0]%/*}/progress.mjs" "$work/progress" 2>/dev/null || echo '::warning::部分阶段计时不可用'
  fi
  if (( status )); then
    args+=(--failed --failed-log "$work/log")
    printf '::error::%s 阶段失败，请查看加密诊断。\n' "$stage"
  fi
  if ! protected_command artifact gather "${args[@]}" "${context[@]}" --warning-output /dev/fd/6 6>&2 >/dev/null 2>&1; then
    echo '::warning::无法加密附带诊断。' >&2
  elif [[ -s "$work/diagnostic.enc" ]]; then
    mv "$work/diagnostic.enc" "$RUNNER_TEMP/$stage-diagnostic.enc" 2>/dev/null || echo '::warning::无法交付附带诊断。' >&2
  fi
  exit "$status"
)

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  private_run "$@"
fi
