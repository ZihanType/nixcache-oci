#!/usr/bin/env bash
# 代理可能在构建开始前退出，此时没有 capture 步骤替它交付错误链。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"

run_context
context+=(--system "${SYSTEM:?}")
work=$(mktemp -d "${RUNNER_TEMP:?}/proxy-diagnostic.XXXXXX")
raw="$work/diagnostic"
trace="$RUNNER_TEMP/nixcache-proxy.private"
log="$RUNNER_TEMP/nixcache-proxy.log"
trap 'rm -f "$raw" "$trace" "$log"' EXIT

# 进程可能来不及写错误链。保留实际失败阶段及仍可读的输出，不把它们回显到 CI。
printf '代理启动失败，阶段 %s。\n' "${OPERATION:?}" > "$raw"
for file in "$trace" "$log"; do
  if [[ -f "$file" && ! -L "$file" && -s "$file" ]]; then
    printf '\n--- %s ---\n' "${file##*/}" >> "$raw"
    cat "$file" >> "$raw" 2>/dev/null || echo '::warning::无法完整读取代理诊断。'
  fi
done

seal_diagnostic "$raw" "$work/proxy-diagnostic.enc"
if [[ -s "$work/proxy-diagnostic.enc" ]]; then
  printf 'diagnostic=%s\n' "$work/proxy-diagnostic.enc" >> "${GITHUB_OUTPUT:?}"
fi
