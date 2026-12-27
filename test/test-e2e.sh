#!/usr/bin/env bash
# 使用同一测试工具和本地 Rust Worker。Vite 在同一工作树中只能串行启动。
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -z ${NIXCACHE_BIN:-} ]]; then
  cargo build --locked -p nixcache --features test-ghcr
  target=$(cargo metadata --locked --no-deps --format-version=1 | jq -r .target_directory)
  export NIXCACHE_BIN="$target/debug/nixcache"
fi
[[ $("$NIXCACHE_BIN" --version) == *test-ghcr* ]]
bash test/test-ghcr-config.sh "$NIXCACHE_BIN"
python3 test/cache-e2e.py "$NIXCACHE_BIN" --package-only
node test/metadata.mjs
node test/device.mjs
node test/publish-one.mjs
node test/publish-closure.mjs
node test/streaming.mjs
node test/isolation.mjs
node test/test-retention.mjs
node test/recovery.mjs
node test/usage.mjs
