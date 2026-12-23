#!/usr/bin/env bash
set -euo pipefail
umask 077
trap 'echo "::warning::观测记录不完整，不影响发布结果。"' ERR
IFS=, read -ra systems <<< "$NIXCACHE_EXPECT_SYSTEMS"
for system in "${systems[@]}"; do
  [[ "$system" =~ ^[a-z0-9_]+-[a-z0-9_]+$ ]]
  file="$RUNNER_TEMP/sample-$system.enc"
  if [[ ! -s $file ]]; then
    gh run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" --name "nixcache-receipt-$system" --dir "$RUNNER_TEMP" || true
  fi
  if [[ ! -s $file ]] || ! NIXCACHE_SYSTEM="$system" nixcache artifact open sample "$file" "$RUNNER_TEMP/sample-$system.json"; then
    echo '::warning::缺少经过认证的平台统计。'
  fi
done
node "$GITHUB_ACTION_PATH/observe.mjs"
nixcache artifact seal observation "$RUNNER_TEMP/observation.json" "$RUNNER_TEMP/observation.enc"
