#!/usr/bin/env bash
# 附件路径只在密封成功后由工具写入，交付失败由 Action 独立告警。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
run_context
work=$(mktemp -d "${RUNNER_TEMP:?}/proxy-diagnostic.XXXXXX")
protected_command artifact gather --stage "${OPERATION:?}" --system "${SYSTEM:?}" \
  --session-outcome "${SESSION_OUTCOME:?}" --github-output "${GITHUB_OUTPUT:?}" \
  --proxy-directory "$RUNNER_TEMP" --output "$work/proxy-diagnostic.enc" \
  "${context[@]}" --warning-output /dev/fd/6 6>&2 >/dev/null 2>&1
