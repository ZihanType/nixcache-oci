#!/usr/bin/env bash
# 仅在发布历史核实通过后准备新计划。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
run_context
stage_args=("${context[@]}" --public-key "${PUBLIC_KEY:?}")
cd "$RUNNER_TEMP"
if [[ "$OBSERVE" == true ]]; then
  stage_args+=(--private-metrics --upload-journal "$RUNNER_TEMP/nixcache-uploads/publish.jsonl")
fi
# shellcheck source=actions/report/stage.sh
source "$GITHUB_ACTION_PATH/../report/stage.sh"
measure_stage renewal
diagnosed prepare publication_command publication prepare --receipts-dir receipts --output plan.enc --level "$LEVEL" --snapshot-ttl-hours "$SNAPSHOT_TTL_HOURS" --round "$ROUND" \
  --input-id-file "$RUNNER_TEMP/input-id" --expect-systems "$EXPECT_SYSTEMS" --receipt-attempts "$RECEIPT_ATTEMPTS" "${stage_args[@]}"
