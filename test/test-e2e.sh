#!/usr/bin/env bash
# 构建两个测试工具。端口由回环服务动态分配，测试工具不会连接线上 GHCR。
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --locked -p nixcache --features test-ghcr
cargo build --locked -p nixcache-ghcr --example ledger-fixture
target=$(cargo metadata --no-deps --format-version=1 | python3 -c 'import sys,json;print(json.load(sys.stdin)["target_directory"])')
bash test/test-ghcr-config.sh "$target/debug/nixcache"
python3 test/cache-e2e.py "$target/debug/nixcache" "$target/debug/examples/ledger-fixture"
