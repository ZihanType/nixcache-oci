#!/usr/bin/env bash
# 独立文件缓存排除 Runner 本地已有产物。探针不得依赖官方回源。
set -euo pipefail
level=$(jq -er '.level' "$1/stats.json")
[[ "$level" == full || "$level" == light ]]
probe_ms=0
runtime_ms=0
IFS=, read -ra systems <<< "$NIXCACHE_EXPECT_SYSTEMS"
for system in "${systems[@]}"; do
  [[ "$system" =~ ^[a-z0-9_]+-[a-z0-9_]+$ ]]
  for mode in probe runtime; do
    if [[ $mode == runtime ]]; then
      if [[ $level != full ]]; then continue; fi
      # 只认 inspect 根据有效回执给出的范围，探针始终独立验收。
      scope=$(jq -er --arg s "$system" 'if .dependencyOnly | index($s) then "dependencies" else "runtime" end' "$1/stats.json")
      if [[ $scope == dependencies ]]; then continue; fi
    fi
    start=$(node -p 'Date.now()')
    args=()
    if [[ $mode == probe ]]; then args+=(--probe-only); fi
    dest=$(mktemp -d "$RUNNER_TEMP/nixcache-verified.XXXXXX")
    nixcache verify --receipt "$1/receipt-$system.json" \
      --to "file://$dest?compression=zstd&compression-level=1" "${args[@]}"
    rm -rf "$dest"
    end=$(node -p 'Date.now()')
    [[ "$start" =~ ^[0-9]+$ && "$end" =~ ^[0-9]+$ ]]
    elapsed=$((end - start))
    if [[ $mode == probe ]]; then
      probe_ms=$((probe_ms + elapsed))
    else
      runtime_ms=$((runtime_ms + elapsed))
    fi
  done
done
# 独占的回环会话只转发本次验收的探针及完整闭包，流式校验直读的字节由工具另计。
curl --fail --silent "$NIXCACHE_PROXY_URL/_status" |
  jq -e --argjson p "$probe_ms" --argjson r "$runtime_ms" \
    '{probeMs:$p,runtimeMs:$r,proxyBytes:.nar_bytes}' > "$1/download.json"
