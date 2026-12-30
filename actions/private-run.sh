#!/usr/bin/env bash
# 原始输出可能含私有提交、构建路径或服务端错误。只允许经过校验的进度进入公开日志。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/runtime.sh"

private_run() (
  stage=$1
  shift
  run_context
  : "${RUNNER_TEMP:?}"
  protected_command artifact check-key || exit 1
  log=$(mktemp "$RUNNER_TEMP/nixcache-private.XXXXXX") || exit 1
  progress=$(mktemp "$RUNNER_TEMP/nixcache-progress.XXXXXX") || exit 1
  trace="$log.trace"
  trap 'rm -f "$log" "$progress" "$trace" "$log.enc"' EXIT
  status=0
  if [[ "$stage" == capture ]]; then
    context+=(--system "${SYSTEM:?}" --input-id-file "${INPUT_ID_FILE:?}")
  fi
  (unset GITHUB_STEP_SUMMARY; "$@" --progress-file "$progress" --diagnostic-output "$trace") >"$log" 2>&1 || status=$?
  node "${BASH_SOURCE[0]%/*}/progress.mjs" "$progress" || echo '::warning::部分阶段计时不可用'
  if (( status )); then
    # 捕获失败时没有完整回执。仅在加密前追加本会话的补传明细，原始日志和路径不进公开输出。
    if [[ $stage == capture ]]; then
      failure="${BUILD_SESSION:?}/capture-failure.json"
      if [[ -f $failure && ! -L $failure ]]; then
        printf '\n' >> "$log"
        jq -ce '{captureFailure: .}' "$failure" >> "$log" 2>/dev/null ||
          echo '::warning::无法读取收尾阶段诊断。'
      fi
      restores="$BUILD_SESSION/restores.json"
      if [[ -f $restores && ! -L $restores ]]; then
        printf '\n' >> "$log"
        jq -ce '{restores: .}' "$restores" >> "$log" 2>/dev/null ||
          echo '::warning::无法读取补传诊断。'
      fi
    fi
    printf '::error::%s 阶段失败，请查看加密诊断。\n' "$stage"
  else
    # 成功命令的普通输出不触发附件。
    : > "$log"
  fi
  if [[ -s "$trace" && ! -L "$trace" ]]; then
    cat "$trace" >> "$log"
  fi
  if [[ "$stage" == capture ]]; then
    for file in "$BUILD_SESSION/capture-recovery.json" "$RUNNER_TEMP/nixcache-proxy.private"; do
      if [[ -f "$file" && ! -L "$file" && -s "$file" ]]; then
        cat "$file" >> "$log" 2>/dev/null || echo '::warning::无法读取代理诊断。'
        rm -f "$file"
      fi
    done
  fi
  if (( status )) && [[ ! -s "$log" ]]; then
    echo '阶段失败，未提供错误文本。' > "$log"
  fi
  seal_diagnostic "$log" "$RUNNER_TEMP/$stage-diagnostic.enc"
  exit "$status"
)

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  private_run "$@"
fi
