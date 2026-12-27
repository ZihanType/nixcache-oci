#!/usr/bin/env bash
# 只按已核实来源下载附件，绝不在同一平台的其他尝试中搜索替代回执。
set -euo pipefail
umask 077
cd "$RUNNER_TEMP"
[[ "$ROUND" =~ ^[1-9][0-9]*$ && "$ROUND" -le "$GITHUB_RUN_ATTEMPT" ]]
jq -e --arg systems "$NIXCACHE_EXPECT_SYSTEMS" --argjson round "$ROUND" '
  type == "object" and keys == ($systems | split(",") | sort)
  and all(.[]; type == "number" and . == floor and . > 0 and . <= $round)
' <<< "$NIXCACHE_RECEIPT_ATTEMPTS" >/dev/null
if (( ROUND < GITHUB_RUN_ATTEMPT )); then
  # 只读重试不依赖短期输入附件，原快照才是最终参与平台的权威来源。
  printf 'retry=true\nsystems=%s\nattempts=%s\n' "$NIXCACHE_EXPECT_SYSTEMS" "$(jq -c . <<< "$NIXCACHE_RECEIPT_ATTEMPTS")" >> "$GITHUB_OUTPUT"
  exit 0
fi
# shellcheck source=actions/report/stage.sh
source "$GITHUB_ACTION_PATH/../report/stage.sh"
measure_stage renewal
echo 'retry=false' >> "$GITHUB_OUTPUT"
download() {
  gh run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" --name "$1" --dir "$2" >/dev/null 2>&1
}
download nixcache-inputs "$RUNNER_TEMP"
nixcache artifact open inputs input.enc input-id
export NIXCACHE_INPUT_ID_FILE="$RUNNER_TEMP/input-id"
# 先关闭，防止附件下载中断让待发布记录继续生效。原生命令会幂等确认关闭。
if [[ "${CLOSE_ONLY:-false}" == true ]]; then
  nixcache publish-close --input-id-file "$NIXCACHE_INPUT_ID_FILE" --cancel
  exit 0
fi
nixcache publish-close --input-id-file "$NIXCACHE_INPUT_ID_FILE"
mkdir receipts
IFS=, read -ra systems <<< "$NIXCACHE_EXPECT_SYSTEMS"
for system in "${systems[@]}"; do
  [[ "$system" =~ ^[a-z0-9_]+-[a-z0-9_]+$ ]]
  attempt=$(jq -er --arg system "$system" '.[$system]' <<< "$NIXCACHE_RECEIPT_ATTEMPTS")
  mkdir "$system"
  if download "nixcache-receipt-$system-attempt-$attempt" "$RUNNER_TEMP/$system"; then
    if [[ -f $system/receipt-$system.enc ]]; then mv "$system/receipt-$system.enc" receipts/; fi
    if [[ -f $system/sample-$system.enc ]]; then mv "$system/sample-$system.enc" .; fi
  fi
done
status=0
nixcache finish-round --receipts-dir receipts --output round.json --diagnostics conflicts.json >finish.log 2>&1 || status=$?
if (( status )); then
  if [[ -s conflicts.json ]]; then cat conflicts.json >> finish.log; fi
  nixcache artifact seal diagnostic finish.log finish-diagnostic.enc
  jq -e '.failed == true' round.json >/dev/null || { echo '::error::无法确认本轮续期。'; exit 1; }
fi
jq -er '"systems="+(.attempts|keys|join(",")), "attempts="+(.attempts|tojson), "failed="+(.failed|tostring)' round.json >> "$GITHUB_OUTPUT"
jq -er '"### 回执核验和统一续期\n\n通过核验的平台数为 "+(.receipts|length|tostring)+"。"+(if .failed then "存在发布冲突或失效回执，整轮失败。" else "本轮已统一续期。" end)' round.json >> "$GITHUB_STEP_SUMMARY"
