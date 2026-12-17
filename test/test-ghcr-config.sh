#!/usr/bin/env bash
# 旧配置必须在任何网络请求前报错，包括显式指定了 GHCR 的调用。
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR/.."
REGISTRY_PORT=1
source test/ghcr-tools.sh
export GITHUB_TOKEN=fixture NIXCACHE_REPO=fixture/cache

expect_rejected() {
    local expected=$1 output
    shift
    if output=$(timeout 5 "$@" 2>&1) || [[ "$output" != *"$expected"* ]]; then
        printf 'Expected rejection mentioning %s, got %s\n' "$expected" "$output" >&2
        exit 1
    fi
}

expect_rejected NIXCACHE_TEST_GHCR_PORT env -u NIXCACHE_TEST_GHCR_PORT "$BUILDER_BIN" list
expect_rejected NIXCACHE_TEST_GHCR_PORT env NIXCACHE_TEST_GHCR_PORT=0 "$PROXY_BIN"
expect_rejected NIXCACHE_TEST_GHCR_PORT env NIXCACHE_TEST_GHCR_PORT=ghcr.io "$PROXY_BIN"
for command in gc purge; do
    expect_rejected --registry "$BUILDER_BIN" "$command" --registry ghcr.io
    expect_rejected --registry-kind "$BUILDER_BIN" "$command" --registry-kind ghcr
    expect_rejected owner/repo "$BUILDER_BIN" "$command" --repo team/repo/nix-cache
    for flag in --strict --no-strict --delete-blobs; do
        expect_rejected "$flag" "$BUILDER_BIN" "$command" "$flag"
    done
    for key in NIXCACHE_DELETE_BLOBS NIXCACHE_STRICT; do
        expect_rejected "$key" env "$key=true" "$BUILDER_BIN" "$command"
    done
done
for policy in reachable last-uploaded; do
    expect_rejected --dry-run "$BUILDER_BIN" gc --policy "$policy" --check-permissions --dry-run
    expect_rejected owner/repo env NIXCACHE_DRY_RUN=false "$BUILDER_BIN" gc --policy "$policy" --check-permissions --repo invalid
    expect_rejected --dry-run env NIXCACHE_DRY_RUN=true "$BUILDER_BIN" gc --policy "$policy" --check-permissions
done
for setting in NIXCACHE_REGISTRY=ghcr.io NIXCACHE_REGISTRY_KIND=ghcr NIXCACHE_REGISTRY= NIXCACHE_REGISTRY=registry.invalid; do
    expect_rejected "${setting%%=*}" env "$setting" "$BUILDER_BIN" purge --all
    expect_rejected "${setting%%=*}" env "$setting" "$PROXY_BIN"
done
expect_rejected --registry "$PROXY_BIN" --registry ghcr.io
expect_rejected --registry-kind "$PROXY_BIN" --registry-kind ghcr
expect_rejected owner/repo env NIXCACHE_REPO=team/repo/nix-cache "$PROXY_BIN"
