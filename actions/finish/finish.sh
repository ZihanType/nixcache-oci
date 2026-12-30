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
diagnosed restore protected_command snapshot restore --input snapshot.enc --round "$ROUND" "${context[@]}" --public-key "$PUBLIC_KEY" > snapshot-scope.json
jq -er --argjson round "$ROUND" --argjson sources "$RECEIPT_ATTEMPTS" '
  select(.round == $round and (.level == "full" or .level == "incremental")) |
  select(.attempts | type == "object" and length > 0 and all(to_entries[]; $sources[.key] == .value)) |
  "round=\(.round)", "level=\(.level)", "systems=\(.attempts|keys|join(","))",
  "attempts=\(.attempts|tojson)", "failed=\(.failed)", "complete=\(.complete)", "frozen-at=\(.frozenAt)"
' snapshot-scope.json >> "$GITHUB_OUTPUT"
jq -er '"### 统一发布\n\n已提交平台数为 "+(.platforms // (.attempts|length) | tostring)+"。"+(if .complete then "已覆盖全部预期平台。" else "只验收已提交范围，整轮保持失败。" end)' snapshot-scope.json >> "$GITHUB_STEP_SUMMARY"
