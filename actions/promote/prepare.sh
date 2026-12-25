#!/usr/bin/env bash
# 本轮的计划和发布记录不可覆盖。附件枚举失败必须停止，避免误判为首次提交。
set -euo pipefail
umask 077
: "${NIXCACHE_EXPECT_SYSTEMS:?}" "${PUBLISH_JOB:?}"
attempt=$(bash "$GITHUB_ACTION_PATH/../receipt-attempt.sh")
plan="nixcache-plan-attempt-$attempt"
record="nixcache-publication-attempt-$attempt"
echo "attempt=$attempt" >> "$GITHUB_OUTPUT"
url="repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID"
files=$(gh api --paginate --slurp "$url/artifacts?per_page=100" | jq -er '[.[].artifacts[].name]')
download() {
  gh run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" --name "$1" --dir "$RUNNER_TEMP"
}
if [[ "$METRICS" == true ]]; then
  mkdir -p "$RUNNER_TEMP/nixcache-uploads"
  export NIXCACHE_UPLOAD_JOURNAL="$RUNNER_TEMP/nixcache-uploads/publish.jsonl"
  # 已发布或只读恢复也有明确的零上传证据。
  printf '{"event":"journal","version":1}\n' > "$NIXCACHE_UPLOAD_JOURNAL" || echo '::warning::计量文件不可写'
fi
if jq -e --arg name "$record" 'index($name) != null' <<< "$files" >/dev/null; then
  download "$record"
  nixcache artifact open publication "$RUNNER_TEMP/publication.enc" "$RUNNER_TEMP/publication.json"
  echo 'operation=published' >> "$GITHUB_OUTPUT"
  exit 0
fi
if jq -e --arg name "$plan" 'index($name) != null' <<< "$files" >/dev/null; then
  download "$plan"
  nixcache artifact open plan "$RUNNER_TEMP/plan.enc" "$RUNNER_TEMP/plan.json"
  echo 'operation=recover' >> "$GITHUB_OUTPUT"
  exit 0
fi

# 附件认证绑定仓库、运行和缓存目标。正文再绑定作业、本次尝试和各平台回执的来源。
preparation_scope() {
  jq -ncS --argjson attempt "$1" --arg job "$PUBLISH_JOB" --argjson receipts "$NIXCACHE_RECEIPT_ATTEMPTS" \
    '{attempt:$attempt, job:$job, receipts:$receipts}'
}
refuse_republication() {
  echo '::error::无法确认先前发布停在提交之前，禁止重复发布，请发起新运行。'
  exit 1
}

# 回执不变时，逐次证明过去没有进入提交。历史断档、重复作业或一次不确定都必须停止。
if (( GITHUB_RUN_ATTEMPT > attempt )); then
  jobs=$(gh api --paginate --slurp "$url/jobs?filter=all&per_page=100")
  failed=$(jq -er --arg name "$PUBLISH_JOB" --argjson current "$GITHUB_RUN_ATTEMPT" --argjson attempt "$attempt" '
    [.[].jobs[] | select(.run_attempt >= $attempt and .run_attempt < $current and .name == $name)] |
    select((map(.run_attempt) | sort) == [range($attempt; $current)]) |
    map(if .conclusion == "skipped" or (.steps == [] and .runner_id == 0) then empty
        elif .status == "completed" and .conclusion == "failure" then .run_attempt
        else error("无法确认先前发布状态") end) | join(" ")' <<< "$jobs") || refuse_republication
  read -ra previous <<< "$failed"
  for prior in "${previous[@]}"; do
    evidence="nixcache-preparation-failure-attempt-$prior"
    jq -e --arg name "$evidence" 'index($name) != null' <<< "$files" >/dev/null || refuse_republication
    download "$evidence"
    path="$RUNNER_TEMP/preparation-$prior"
    nixcache artifact open preparation-failure "$path.enc" "$path.json"
    preparation_scope "$prior" | cmp -s - "$path.json" || refuse_republication
  done
fi
# 仅新计划写入范围。Action 只在进入提交步骤前失败时才会加密并交付凭据。
preparation_scope "$GITHUB_RUN_ATTEMPT" > "$RUNNER_TEMP/preparation-$GITHUB_RUN_ATTEMPT.json"
download nixcache-inputs
nixcache artifact open inputs "$RUNNER_TEMP/input.enc" "$RUNNER_TEMP/input-id"
export NIXCACHE_RECEIPTS_DIR="$RUNNER_TEMP/opened-receipts"
export NIXCACHE_METADATA_CACHE_DIR="$RUNNER_TEMP/nixcache-metadata"
mkdir "$NIXCACHE_RECEIPTS_DIR"
mkdir -p "$NIXCACHE_METADATA_CACHE_DIR"
NIXCACHE_INPUT_ID=$(cat "$RUNNER_TEMP/input-id")
export NIXCACHE_INPUT_ID
: "${NIXCACHE_INPUT_ID:?}"
IFS=, read -ra platforms <<< "$NIXCACHE_EXPECT_SYSTEMS"
for system in "${platforms[@]}"; do
  [[ "$system" =~ ^[a-z0-9_]+-[a-z0-9_]+$ ]]
  download "nixcache-receipt-$system"
  NIXCACHE_SYSTEM="$system" nixcache artifact open receipt \
    "$RUNNER_TEMP/receipt-$system.enc" "$NIXCACHE_RECEIPTS_DIR/receipt-$system.json"
done
bash "$GITHUB_ACTION_PATH/../private-run.sh" promote nixcache promote --plan "$RUNNER_TEMP/plan.json"
unset NIXCACHE_INPUT_ID
nixcache artifact seal plan "$RUNNER_TEMP/plan.json" "$RUNNER_TEMP/plan.enc"
echo 'operation=commit' >> "$GITHUB_OUTPUT"
