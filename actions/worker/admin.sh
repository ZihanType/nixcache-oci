#!/usr/bin/env bash
# 受信管理员在排空调度后使用，复用同一清单、临时迁移和远端核对入口。
set -euo pipefail
[[ -z ${GITHUB_ACTIONS:-} && -z ${CLOUDFLARE_API_TOKEN:-} && -z ${CLOUDFLARE_API_BASE_URL:-} ]]
[[ $# == 1 && ( $1 == inspect || $1 == deploy ) ]] || { echo '请选择 inspect 或 deploy' >&2; exit 2; }
root=$(cd "$(dirname "$0")/../.." && pwd -P)
export RUNNER_TEMP
RUNNER_TEMP=$(mktemp -d)
trap 'rmdir "$RUNNER_TEMP" 2>/dev/null || true' EXIT
cd "$root/crates/nixcache-worker"
node "$root/actions/worker/install.mjs"
npm ci --no-fund --no-audit
node "$root/actions/worker/preflight.mjs"
node "$root/actions/worker/remote.mjs" "admin-$1"
