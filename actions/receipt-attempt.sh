#!/usr/bin/env bash
# 发布凭据按本组回执中最新的构建尝试编号命名。只重跑发布或验收时沿用原编号。
set -euo pipefail
: "${NIXCACHE_EXPECT_SYSTEMS:?}" "${NIXCACHE_RECEIPT_ATTEMPTS:?}" "${GITHUB_RUN_ATTEMPT:?}"
jq -er --arg systems "$NIXCACHE_EXPECT_SYSTEMS" --argjson current "$GITHUB_RUN_ATTEMPT" '
  select(type == "object" and length > 0 and keys == ($systems | split(",") | sort)) |
  select(all(.[]; type == "number" and . == floor and . > 0 and . <= $current)) |
  [.[]] | max' <<< "$NIXCACHE_RECEIPT_ATTEMPTS"
