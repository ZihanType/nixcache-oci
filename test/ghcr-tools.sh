#!/usr/bin/env bash
# 仅由本机 GHCR 集成测试加载。旧工具会忽略测试端口，不能直接从 PATH 取用。
if [[ -n "${PRECOMPILED_BIN_DIR:-}" ]]; then
    BUILDER_BIN="${BUILDER_BIN:-$PRECOMPILED_BIN_DIR/nixcache-builder}"
    PROXY_BIN="${PROXY_BIN:-$PRECOMPILED_BIN_DIR/nixcache-proxy}"
elif [[ -z "${BUILDER_BIN:-}" || -z "${PROXY_BIN:-}" ]]; then
    cargo build --locked --features nixcache-cli/test-ghcr --bin nixcache-builder --bin nixcache-proxy
    tool_dir=$(cargo metadata --no-deps --format-version=1 | python3 -c 'import sys,json;print(json.load(sys.stdin)["target_directory"])')
    BUILDER_BIN="${BUILDER_BIN:-$tool_dir/debug/nixcache-builder}"
    PROXY_BIN="${PROXY_BIN:-$tool_dir/debug/nixcache-proxy}"
fi
for tool in "$BUILDER_BIN" "$PROXY_BIN"; do
    if [[ "$("$tool" --version)" != *" test-ghcr" ]]; then
        echo "Local integration tests require test-ghcr binaries ($tool)" >&2
        exit 1
    fi
done
export NIXCACHE_TEST_GHCR_PORT="${REGISTRY_PORT:?}"
export NIXCACHE_PROXY_BIN="$PROXY_BIN"
