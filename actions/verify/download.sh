#!/usr/bin/env bash
# 独立文件缓存排除 Runner 本地已有产物。探针不得依赖官方回源。
set -euo pipefail
IFS=, read -ra systems <<< "$NIXCACHE_EXPECT_SYSTEMS"
for system in "${systems[@]}"; do
  [[ "$system" =~ ^[a-z0-9_]+-[a-z0-9_]+$ ]]
  for mode in probe runtime; do
    args=()
    if [[ $mode == probe ]]; then args+=(--probe-only); fi
    dest=$(mktemp -d "$RUNNER_TEMP/nixcache-verified.XXXXXX")
    nixcache verify --receipt "$1/receipt-$system.json" \
      --to "file://$dest?compression=zstd&compression-level=1" "${args[@]}"
    rm -rf "$dest"
  done
done
