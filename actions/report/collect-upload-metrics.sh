#!/usr/bin/env bash
# 逐个指定输出目录，保证只有一个 artifact 时也保留来源名称和重跑次数。
set -euo pipefail
: "${GITHUB_REPOSITORY:?}" "${GITHUB_RUN_ID:?}" "${NIXCACHE_UPLOADS_DIR:?}"
mkdir -p "$NIXCACHE_UPLOADS_DIR"
gh api --paginate --slurp "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/artifacts?per_page=100" \
  | jq -r '[.[].artifacts[] | select(.name | test("^nixcache-upload-(build-[a-z0-9_-]+|prepare|publish|gc)-attempt-[0-9]+$")) | .name] | unique | .[]' \
  > "$NIXCACHE_UPLOADS_DIR/artifacts.txt"
while IFS= read -r name; do
  if ! gh run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" \
    --name "$name" --dir "$NIXCACHE_UPLOADS_DIR/$name"; then
    echo '::warning::部分计量产物不可下载，报告会标记缺失。'
  fi
done < "$NIXCACHE_UPLOADS_DIR/artifacts.txt"
