#!/usr/bin/env bash
# 公开告警使用独立描述符。混合了外部原文的 stdout 和 stderr 只能交由工具密封。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/runtime.sh"

private_run() (
  stage=$1
  shift
  : "${RUNNER_TEMP:?}"
  protected_command artifact check-key || exit 1
  unset GITHUB_STEP_SUMMARY
  if ! work=$(mktemp -d "$RUNNER_TEMP/nixcache-private.XXXXXX"); then
    echo '::warning::无法创建附带诊断目录。' >&2
    diagnosed "$stage" "$@" --warning-output /dev/fd/6 6>&2 >/dev/null 2>&1
    exit $?
  fi
  trap 'rm -rf "$work"' EXIT
  # 子 shell 独占本次新建的日志，Rust 等操作结束后才读取并密封失败原文。
  exec 6>&2 >"$work/log" 2>&1
  diagnosed "$stage" "$@" --warning-output /dev/fd/6 --diagnostic-log "$work/log"
)

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  private_run "$@"
fi
