#!/usr/bin/env bash
# 启动失败或停止时补交尚未交付的记录。只向工作流公开本次新建的密文。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
run_context
work=$(mktemp -d "${RUNNER_TEMP:?}/proxy-diagnostic.XXXXXX")
args=(--stage "${OPERATION:?}" --system "${SYSTEM:?}" --proxy-directory "$RUNNER_TEMP" --output "$work/proxy-diagnostic.enc")
if [[ "$OPERATION" != stop || "${SESSION_OUTCOME:-}" == failure ]]; then args+=(--failed); fi
if ! protected_command artifact gather "${args[@]}" "${context[@]}" --warning-output /dev/fd/6 6>&2 >/dev/null 2>&1; then
  echo '::warning::无法加密代理诊断。' >&2
elif [[ -s "$work/proxy-diagnostic.enc" ]]; then
  printf 'diagnostic=%s\n' "$work/proxy-diagnostic.enc" >> "${GITHUB_OUTPUT:?}"
fi
