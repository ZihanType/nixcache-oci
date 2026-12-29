#!/usr/bin/env bash
# 不支持的目标和回收配置必须在任何网络请求前报错。
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR/.."
NIXCACHE_BIN="$1"
[[ "$("$NIXCACHE_BIN" --version)" == *" test-ghcr" ]] || exit 1
export NIXCACHE_TEST_GHCR_PORT=1
export NIXCACHE_RETENTION_DAYS=7 NIXCACHE_SNAPSHOT_RETENTION_DAYS=2
export GITHUB_TOKEN=fixture NIXCACHE_REPO=fixture/cache

expect_rejected() {
    local expected=$1 output
    shift
    if output=$(timeout 5 "$@" 2>&1) || [[ "$output" != *"$expected"* ]]; then
        printf 'Expected rejection mentioning %s, got %s\n' "$expected" "$output" >&2
        exit 1
    fi
}

expect_rejected NIXCACHE_TEST_GHCR_PORT env -u NIXCACHE_TEST_GHCR_PORT "$NIXCACHE_BIN" list
expect_rejected NIXCACHE_TEST_GHCR_PORT env NIXCACHE_TEST_GHCR_PORT=0 "$NIXCACHE_BIN" proxy
expect_rejected NIXCACHE_TEST_GHCR_PORT env NIXCACHE_TEST_GHCR_PORT=ghcr.io "$NIXCACHE_BIN" proxy
expect_rejected promote "$NIXCACHE_BIN" promote
expect_rejected publication "$NIXCACHE_BIN" publication inspect
expect_rejected publication "$NIXCACHE_BIN" publication recover
expect_rejected verify "$NIXCACHE_BIN" verify --receipt old
expect_rejected --reason "$NIXCACHE_BIN" snapshot verify --round 1 --input encrypted --reason daily
expect_rejected --path "$NIXCACHE_BIN" capture --path p
# 已选中架构时仍需在连接回环服务前拒绝错误的时间条件。
expect_rejected --older-than "$NIXCACHE_BIN" list --system x86_64-linux --older-than 30x
expect_rejected --older-than "$NIXCACHE_BIN" list --all --older-than=-7d
expect_rejected --newer-than env NIXCACHE_NEWER_THAN=1天 "$NIXCACHE_BIN" list --all
expect_rejected --prepare-private "$NIXCACHE_BIN" capture --prepare-private
expect_rejected owner/repo "$NIXCACHE_BIN" init --repo invalid
expect_rejected --registry "$NIXCACHE_BIN" gc --registry ghcr.io
expect_rejected --registry-kind "$NIXCACHE_BIN" gc --registry-kind ghcr
expect_rejected owner/repo "$NIXCACHE_BIN" gc --repo team/repo/nix-cache
for flag in --strict --no-strict --delete-blobs; do
    expect_rejected "$flag" "$NIXCACHE_BIN" gc "$flag"
done
for key in NIXCACHE_DELETE_BLOBS NIXCACHE_STRICT; do
    expect_rejected "$key" env "$key=true" "$NIXCACHE_BIN" gc
done
expect_rejected --dry-run "$NIXCACHE_BIN" gc --check-permissions --dry-run
expect_rejected owner/repo "$NIXCACHE_BIN" gc --check-permissions --repo invalid
expect_rejected --dry-run env NIXCACHE_DRY_RUN=true "$NIXCACHE_BIN" gc --check-permissions
expect_rejected --repo "$NIXCACHE_BIN" delete-package --confirm preview-value
expect_rejected --confirm "$NIXCACHE_BIN" delete-package --repo owner/cache --confirm
expect_rejected --confirm "$NIXCACHE_BIN" delete-package --repo owner/cache
for setting in NIXCACHE_REGISTRY=ghcr.io NIXCACHE_REGISTRY_KIND=ghcr NIXCACHE_REGISTRY= NIXCACHE_REGISTRY=registry.invalid; do
    expect_rejected "${setting%%=*}" env "$setting" "$NIXCACHE_BIN" gc --dry-run
    expect_rejected "${setting%%=*}" env "$setting" "$NIXCACHE_BIN" proxy
done
expect_rejected --registry "$NIXCACHE_BIN" proxy --registry ghcr.io
expect_rejected --registry-kind "$NIXCACHE_BIN" proxy --registry-kind ghcr
expect_rejected owner/repo env NIXCACHE_REPO=team/repo/nix-cache "$NIXCACHE_BIN" proxy
