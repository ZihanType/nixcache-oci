# shellcheck shell=bash
# 与复用报告共用一次校验过的工作流上下文。
trap 'echo "::warning::观测记录不完整，不影响发布结果。"' ERR
trap 'rm -f "$RUNNER_TEMP/publication.json"' EXIT
protected_command artifact open snapshot "$RUNNER_TEMP/snapshot.enc" "$RUNNER_TEMP/publication.json" "$@"
IFS=, read -ra systems <<< "$EXPECT_SYSTEMS"
for system in "${systems[@]}"; do
  [[ "$system" =~ ^[a-z0-9_]+-[a-z0-9_]+$ ]]
  file="$RUNNER_TEMP/sample-$system.enc"
  if [[ ! -s $file ]] || ! protected_command artifact open sample "$file" "$RUNNER_TEMP/sample-$system.json" --system "$system" "$@"; then
    echo '::warning::缺少经过认证的平台统计。'
  fi
done
node "${BASH_SOURCE[0]%/*}/observe.mjs" "$PREWARM"
protected_command artifact seal observation "$RUNNER_TEMP/observation.json" "$RUNNER_TEMP/observation.enc" "$@"
