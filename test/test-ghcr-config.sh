#!/usr/bin/env bash
# 所有无效配置均须在连接回环服务前报错。进程环境不能选择目标、凭据或回收范围。
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR/.."
binary="$1"
[[ "$("$binary" --version)" == *" test-ghcr" ]] || exit 1
# 用合成参数核对本地诊断。工作流的固定分类单独验证。
unset GITHUB_ACTIONS
export NIXCACHE_TEST_GHCR_PORT=1 NIXCACHE_RETENTION_DAYS=7 NIXCACHE_SNAPSHOT_RETENTION_DAYS=2
export GITHUB_TOKEN=fixture GH_TOKEN=other NIXCACHE_REPO=fixture/cache NIXCACHE_DRY_RUN=true
export NIXCACHE_REGISTRY=other.example NIXCACHE_GC_POLICY=all NIXCACHE_DELETE_BLOBS=true

expect_rejected() {
    local expected=$1 output
    shift
    if output=$(timeout 5 "$binary" "$@" 2>&1) || [[ "$output" != *"$expected"* ]]; then
        printf '期望错误提到 %s，实际为 %s\n' "$expected" "$output" >&2
        exit 1
    fi
}

expect_rejected --test-ghcr-port init --repo fixture/cache
expect_rejected --test-ghcr-port init --repo fixture/cache --test-ghcr-port 0
expect_rejected --test-ghcr-port init --repo fixture/cache --test-ghcr-port ghcr.io
expect_rejected --github-token-file init --repo fixture/cache --test-ghcr-port 1
expect_rejected --repo init --test-ghcr-port 1
expect_rejected --reason snapshot verify --round 1 --input encrypted --reason daily
expect_rejected --older-than list --repo fixture/cache --system x86_64-linux --older-than 30x --test-ghcr-port 1
expect_rejected --older-than list --repo fixture/cache --all --older-than=-7d --test-ghcr-port 1
expect_rejected --newer-than list --repo fixture/cache --all --newer-than 1天 --test-ghcr-port 1
expect_rejected owner/repo init --repo invalid --test-ghcr-port 1
expect_rejected owner/repo gc --mode check-permissions --repo team/repo/nix-cache --test-ghcr-port 1
expect_rejected --unknown gc --unknown
expect_rejected --mode gc --repo fixture/cache --test-ghcr-port 1
expect_rejected --dry-run gc --repo fixture/cache --mode apply --dry-run
expect_rejected --check-permissions gc --repo fixture/cache --mode dry-run --check-permissions
for option in --max-deletions --retention-days --snapshot-retention-days; do
    expect_rejected 'check-permissions 不接受' gc --repo fixture/cache --mode check-permissions "$option" 1 --test-ghcr-port 1
done
for mode in apply dry-run; do
    expect_rejected --retention-days gc --repo fixture/cache --mode "$mode" --snapshot-retention-days 2 --max-deletions 3
    expect_rejected --snapshot-retention-days gc --repo fixture/cache --mode "$mode" --retention-days 2 --max-deletions 3
    expect_rejected --max-deletions gc --repo fixture/cache --mode "$mode" --retention-days 2 --snapshot-retention-days 1
done
expect_rejected --backup report overview --repo fixture/ci --backup unused --artifact-key-stored
expect_rejected --backup artifact decrypt --backup unused --artifact-key-file unused input
expect_rejected --repo delete-package --confirm "sha256:$(printf "%064d" 0)"
expect_rejected --confirm delete-package --repo owner/cache --confirm preview-value
expect_rejected --confirm delete-package --repo owner/cache --confirm
expect_rejected --confirm delete-package --repo owner/cache
for option in --sort-by --sort-order --cascade --system --min-size --max-size; do
    expect_rejected "$option" list --repo fixture/cache "$option" invalid --test-ghcr-port 1
done
expect_rejected --all list --repo fixture/cache --all --patterns foo --test-ghcr-port 1
expect_rejected --min-size list --repo fixture/cache --min-size 2G --max-size 1G --test-ghcr-port 1
expect_rejected --older-than list --repo fixture/cache --older-than 30d --newer-than 7d --test-ghcr-port 1
expect_rejected --attributes list --repo fixture/cache --flake-path . --test-ghcr-port 1
