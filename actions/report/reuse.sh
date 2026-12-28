#!/usr/bin/env bash
# 与只读验收并行，复用报告从同一份认证的发布记录选择样本，不重新推断参与平台。
set -euo pipefail
umask 077
cd "$RUNNER_TEMP"
[[ "$ROUND" =~ ^[1-9][0-9]*$ && "$ROUND" -le "$GITHUB_RUN_ATTEMPT" ]]
bash "$GITHUB_ACTION_PATH/../restore-snapshot.sh" > report-scope.json
jq -e --argjson expected "$NIXCACHE_RECEIPT_ATTEMPTS" --argjson round "$ROUND" '
  .round == $round and .attempts == $expected and (.attempts | length > 0)
' report-scope.json >/dev/null
NIXCACHE_EXPECT_SYSTEMS=$(jq -r '.attempts | keys | join(",")' report-scope.json)
export NIXCACHE_EXPECT_SYSTEMS
while read -r system attempt; do
  [[ "$system" =~ ^[a-z0-9_]+-[a-z0-9_]+$ && "$attempt" =~ ^[1-9][0-9]*$ && "$attempt" -le "$ROUND" ]]
  env -u NIXCACHE_ARTIFACT_KEY gh run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" \
    --name "nixcache-receipt-$system-attempt-$attempt" --dir "$RUNNER_TEMP" >/dev/null 2>&1 ||
    echo '::warning::未能下载原平台观测样本。'
done < <(jq -r '.attempts | to_entries[] | "\(.key) \(.value)"' report-scope.json)
unset GH_TOKEN
bash "$GITHUB_ACTION_PATH/../finish/observe.sh"
