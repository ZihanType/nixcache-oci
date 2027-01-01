#!/usr/bin/env bash
# 只在计划上传成功后提交一次。带有计划的重试只能只读查证，已有记录时只恢复验收范围。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
run_context
stage_args=("${context[@]}" --public-key "${PUBLIC_KEY:?}")
cd "$RUNNER_TEMP"
[[ "$ROUND" =~ ^[1-9][0-9]*$ && "$ROUND" -le "$GITHUB_RUN_ATTEMPT" ]]
# shellcheck source=actions/report/stage.sh
source "$GITHUB_ACTION_PATH/../report/stage.sh"
if [[ "$OBSERVE" == true ]]; then
  stage_args+=(--private-metrics --upload-journal "$RUNNER_TEMP/nixcache-uploads/publish.jsonl")
fi
case "$OPERATION" in
  commit) measure_stage freeze ;;
  recover|published) measure_stage restore ;;
  *) exit 1 ;;
esac
if [[ "$OPERATION" != published ]]; then
  diagnosed publish publication_command publication "$OPERATION" --input plan.enc --output snapshot.enc --round "$ROUND" \
    --expect-systems "$EXPECT_SYSTEMS" --receipt-attempts "$RECEIPT_ATTEMPTS" "${stage_args[@]}"
fi
diagnosed restore protected_command snapshot restore --input snapshot.enc --round "$ROUND" "${context[@]}" --public-key "$PUBLIC_KEY" \
  --receipt-attempts "$RECEIPT_ATTEMPTS" --github-output "$GITHUB_OUTPUT" --summary "$GITHUB_STEP_SUMMARY" >/dev/null
