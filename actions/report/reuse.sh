#!/usr/bin/env bash
# 与只读验收并行，复用报告从同一份认证的发布记录选择样本，不重新推断参与平台。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
run_context
stage_args=("${context[@]}" --public-key "${PUBLIC_KEY:?}")
cd "$RUNNER_TEMP"
[[ "$ROUND" =~ ^[1-9][0-9]*$ && "$ROUND" -le "$GITHUB_RUN_ATTEMPT" ]]
# shellcheck source=actions/restore-snapshot.sh
source "$GITHUB_ACTION_PATH/../restore-snapshot.sh" "${stage_args[@]}" > report-scope.json
jq -e --argjson expected "$RECEIPT_ATTEMPTS" --argjson round "$ROUND" '
  .round == $round and .attempts == $expected and (.attempts | length > 0)
' report-scope.json >/dev/null
EXPECT_SYSTEMS=$(jq -r '.attempts | keys | join(",")' report-scope.json)
while read -r system attempt; do
  [[ "$system" =~ ^[a-z0-9_]+-[a-z0-9_]+$ && "$attempt" =~ ^[1-9][0-9]*$ && "$attempt" -le "$ROUND" ]]
  github run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" \
    --name "nixcache-receipt-$system-attempt-$attempt" --dir "$RUNNER_TEMP" >/dev/null 2>&1 ||
    echo '::warning::未能下载原平台观测样本。'
done < <(jq -r '.attempts | to_entries[] | "\(.key) \(.value)"' report-scope.json)
# shellcheck source=actions/finish/observe.sh
source "$GITHUB_ACTION_PATH/../finish/observe.sh" "${context[@]}"
