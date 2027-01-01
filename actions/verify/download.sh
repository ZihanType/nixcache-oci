#!/usr/bin/env bash
# 只读取同一运行中实际构建轮次的密文。不能按回执尝试或重跑编号搜索替代附件。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
run_context
stage_args=("${context[@]}" --public-key "${PUBLIC_KEY:?}")
cd "$RUNNER_TEMP"
# shellcheck source=actions/report/stage.sh
source "$GITHUB_ACTION_PATH/../report/stage.sh"
measure_stage verify
mkdir -p verification
diagnosed download registry_command snapshot download --round "$ROUND" --output-directory "$RUNNER_TEMP" "${stage_args[@]}"
diagnosed verification publication_command snapshot verify --input snapshot.enc --round "$ROUND" \
  --receipt-attempts "$RECEIPT_ATTEMPTS" --diagnostics verify-diagnostic.enc --repair-directory repair \
  --summary "$GITHUB_STEP_SUMMARY" "${stage_args[@]}" > verification/download.json
