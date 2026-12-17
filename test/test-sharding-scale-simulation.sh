#!/usr/bin/env bash
# 只生成内存样本，不需要 Docker 或授权凭据。
set -euo pipefail
cd "$(dirname "$0")/.."
cargo run --locked --release -p sharding-scale-sim -- "$@"
