#!/usr/bin/env bash
set -euo pipefail
umask 077
trap 'echo "::warning::观测记录不完整，不影响发布结果。"' ERR
unset NIXCACHE_SYSTEM NIXCACHE_INPUT_ID
trap 'rm -f "$RUNNER_TEMP/publication.json"' EXIT
nixcache artifact open snapshot "$RUNNER_TEMP/snapshot.enc" "$RUNNER_TEMP/publication.json"
IFS=, read -ra systems <<< "$NIXCACHE_EXPECT_SYSTEMS"
for system in "${systems[@]}"; do
  [[ "$system" =~ ^[a-z0-9_]+-[a-z0-9_]+$ ]]
  file="$RUNNER_TEMP/sample-$system.enc"
  if [[ ! -s $file ]] || ! NIXCACHE_SYSTEM="$system" nixcache artifact open sample "$file" "$RUNNER_TEMP/sample-$system.json"; then
    echo '::warning::缺少经过认证的平台统计。'
  fi
done
env -u NIXCACHE_ARTIFACT_KEY node "$(dirname "$0")/observe.mjs"
nixcache artifact seal observation "$RUNNER_TEMP/observation.json" "$RUNNER_TEMP/observation.enc"
