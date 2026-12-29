#!/usr/bin/env bash
# 逐个指定输出目录，保证只有一个 artifact 时也保留来源名称和重跑次数。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
uploads_dir=$1
: "${GITHUB_REPOSITORY:?}" "${GITHUB_RUN_ID:?}" "${uploads_dir:?}"
mkdir -p "$uploads_dir"
github api --paginate --slurp "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/artifacts?per_page=100" \
  | node "${BASH_SOURCE[0]%/*}/summary.mjs" artifacts \
  > "$uploads_dir/artifacts.txt"
while IFS= read -r name; do
  if ! github run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" \
    --name "$name" --dir "$uploads_dir/$name"; then
    echo '::warning::部分计量产物不可下载，报告会标记缺失。'
  fi
done < "$uploads_dir/artifacts.txt"
