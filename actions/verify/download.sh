#!/usr/bin/env bash
# 只读取同一运行中实际构建轮次的密文。不能按回执尝试或重跑编号搜索替代附件。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
run_context
stage_args=("${context[@]}" --public-key "${PUBLIC_KEY:?}")
cd "$RUNNER_TEMP"
[[ "$ROUND" =~ ^[1-9][0-9]*$ && "$ROUND" -le "$GITHUB_RUN_ATTEMPT" ]] || exit 1
# shellcheck source=actions/report/stage.sh
source "$GITHUB_ACTION_PATH/../report/stage.sh"
measure_stage verify
VERIFY_START=$(node -p 'Date.now()')
mkdir -p verification
# shellcheck source=actions/restore-snapshot.sh
source "$GITHUB_ACTION_PATH/../restore-snapshot.sh" "${stage_args[@]}" > verification/stats.json
if ! jq -e --argjson attempts "$RECEIPT_ATTEMPTS" --argjson round "$ROUND" \
    '.round == $round and .attempts == $attempts' verification/stats.json >/dev/null; then
  echo '::error::快照与平台回执来源不符，请重新构建。'
  exit 1
fi
summary() {
  node "$GITHUB_ACTION_PATH/summary.mjs" "$1" "$VERIFY_START"
}
summary space
if ! diagnosed verification publication_command snapshot verify --input snapshot.enc --round "$ROUND" --diagnostics verify-diagnostic.enc "${stage_args[@]}" > verification/download.json; then
  # 归档故障仍有可公开的分类计量。材料无法还原时没有可信统计。
  if [[ -s verification/download.json ]]; then
    # 仅交付原始密文，原运行保持失败，不等待修复队列。
    if [[ -s verify-diagnostic.enc ]] && jq -e '.faults | .missing > 0 or .conflict > 0' verification/download.json >/dev/null; then
      mkdir repair
      cp snapshot.enc verify-diagnostic.enc repair/
    fi
    summary report
  fi
  exit 1
fi
summary report
