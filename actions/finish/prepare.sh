#!/usr/bin/env bash
# 只接受工作流从实际作业确认的来源尝试。首次提交必须先交付不可覆盖的加密计划。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
run_context
stage_args=("${context[@]}" --public-key "${PUBLIC_KEY:?}")
cd "$RUNNER_TEMP"
: "${EXPECT_SYSTEMS:?}" "${PUBLISH_JOB:?}"
[[ "$ROUND" =~ ^[1-9][0-9]*$ && "$ROUND" -le "$GITHUB_RUN_ATTEMPT" ]]
[[ "$INPUT_ATTEMPT" =~ ^[1-9][0-9]*$ && "$INPUT_ATTEMPT" -le "$ROUND" ]]
jq -e --arg systems "$EXPECT_SYSTEMS" --argjson round "$ROUND" '
  type == "object" and length > 0 and (keys - ($systems | split(",")) | length == 0)
  and all(keys[]; test("^[a-z0-9_]+-[a-z0-9_]+$"))
  and all(.[]; type == "number" and . == floor and . > 0 and . <= $round)
' <<< "$RECEIPT_ATTEMPTS" >/dev/null
url="repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID"
plan="nixcache-plan-attempt-$ROUND"
record="nixcache-snapshot-attempt-$ROUND"
# 失败和分页缺口都不能当成没有发布。过期附件仍计入，下载失败时停止。
files=$(github api --paginate --slurp "$url/artifacts?per_page=100" | jq -er '
  .[0].total_count as $total | [.[].artifacts[].name] | select(length == $total and length == (unique | length))')
download() {
  github run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" --name "$1" --dir "$2" >/dev/null 2>&1
}
has() {
  jq -e --arg name "$1" 'index($name) != null' <<< "$files" >/dev/null
}
if [[ "$OBSERVE" == true ]]; then
  mkdir -p nixcache-uploads
  stage_args+=(--private-metrics --upload-journal "$RUNNER_TEMP/nixcache-uploads/publish.jsonl")
  printf '{"event":"journal","version":1}\n' > "$RUNNER_TEMP/nixcache-uploads/publish.jsonl"
fi
if has "$record"; then
  download "$record" "$RUNNER_TEMP"
  echo 'operation=published' >> "$GITHUB_OUTPUT"
  exit 0
fi
if has "$plan"; then
  download "$plan" "$RUNNER_TEMP"
  echo 'operation=recover' >> "$GITHUB_OUTPUT"
  exit 0
fi

# 仅当已确认此前所有尝试都未进入提交，才允许重新核实同一组输入和回执。
preparation_scope() {
  jq -ncS --argjson attempt "$1" --arg job "$PUBLISH_JOB" --argjson receipts "$RECEIPT_ATTEMPTS" \
    --argjson round "$ROUND" --argjson input "$INPUT_ATTEMPT" --arg systems "$EXPECT_SYSTEMS" \
    '{attempt:$attempt, job:$job, receipts:$receipts, round:$round, input:$input, systems:$systems}'
}

refuse_republication() {
  echo '::error::无法确认先前发布停在提交之前，禁止重复发布，请发起新运行。'
  exit 1
}

# 回执不变时，逐次证明过去没有进入提交。历史断档、重复作业或一次不确定都必须停止。
if (( GITHUB_RUN_ATTEMPT > ROUND )); then
  jobs=$(github api --paginate --slurp "$url/jobs?filter=all&per_page=100")
  failed=$(jq -er --arg name "$PUBLISH_JOB" --argjson current "$GITHUB_RUN_ATTEMPT" --argjson attempt "$ROUND" '
    [.[].jobs[] | select(.run_attempt >= $attempt and .run_attempt < $current and .name == $name)] |
    select((map(.run_attempt) | sort) == [range($attempt; $current)]) |
    map(if .conclusion == "skipped" or (.steps == [] and .runner_id == 0) then empty
        elif .status == "completed" and .conclusion == "failure" then .run_attempt
        else error("无法确认先前发布状态") end) | join(" ")' <<< "$jobs") || refuse_republication
  read -ra previous <<< "$failed"
  for prior in "${previous[@]}"; do
    evidence="nixcache-preparation-failure-attempt-$prior"
    jq -e --arg name "$evidence" 'index($name) != null' <<< "$files" >/dev/null || refuse_republication
    download "$evidence" "$RUNNER_TEMP"
    path="$RUNNER_TEMP/preparation-$prior"
    protected_command artifact open preparation-failure "$path.enc" "$path.json" "${context[@]}"
    preparation_scope "$prior" | cmp -s - "$path.json" || refuse_republication
  done
fi
# 只有通过全部历史核对后，提交前失败才可留下本次尝试的未提交凭据。
preparation_scope "$GITHUB_RUN_ATTEMPT" > "preparation-$GITHUB_RUN_ATTEMPT.json"
# shellcheck source=actions/report/stage.sh
source "$GITHUB_ACTION_PATH/../report/stage.sh"
measure_stage renewal
download "nixcache-inputs-attempt-$INPUT_ATTEMPT" "$RUNNER_TEMP"
protected_command artifact open inputs input.enc input-id "${context[@]}"
mkdir receipts
while read -r system; do
  attempt=$(jq -er --arg system "$system" '.[$system]' <<< "$RECEIPT_ATTEMPTS")
  mkdir "$system"
  if download "nixcache-receipt-$system-attempt-$attempt" "$RUNNER_TEMP/$system"; then
    if [[ -f $system/receipt-$system.enc ]]; then mv "$system/receipt-$system.enc" receipts/; fi
  fi
done < <(jq -r 'keys[]' <<< "$RECEIPT_ATTEMPTS")
diagnosed prepare publication_command publication prepare --receipts-dir receipts --output plan.enc --reason "$REASON" --round "$ROUND" \
  --input-id-file "$RUNNER_TEMP/input-id" --expect-systems "$EXPECT_SYSTEMS" --receipt-attempts "$RECEIPT_ATTEMPTS" "${stage_args[@]}"
echo 'operation=commit' >> "$GITHUB_OUTPUT"
