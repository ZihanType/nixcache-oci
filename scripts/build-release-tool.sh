#!/usr/bin/env bash
set -euo pipefail

target=${1:?缺少发行目标}
# 固定为 Unix 纪元后 1 秒，让 mimalloc 的 __DATE__ 和 __TIME__ 不随构建或提交变化。
export SOURCE_DATE_EPOCH=1
# Zig 可能复用按旧时间编译的 C 目标文件，按固定时间隔离本地缓存。
export ZIG_LOCAL_CACHE_DIR="${ZIG_LOCAL_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}}/nixcache-epoch-$SOURCE_DATE_EPOCH"

if [[ "$target" == aarch64-apple-darwin ]]; then
  export MACOSX_DEPLOYMENT_TARGET=11.0
  # 在 Zig 计算 Mach-O UUID 前排除含临时路径和修改时间的 N_OSO 记录。
  export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="-Lframework=$PWD/scripts/darwin -C link-arg=-s"
fi

# 测试工具与正式工具共用编译环境，仅改变 Cargo 的目标和功能。
case ${2:-release} in
  release)
    cargo zigbuild --locked --release --target "$target" --bin nixcache
    ;;
  test-ghcr)
    cargo zigbuild --locked --release --target "$target" --features nixcache/test-ghcr --bin nixcache
    cargo zigbuild --locked --release --target "$target" -p nixcache-ghcr --example ledger-fixture
    ;;
  *)
    echo "未知构建模式：$2" >&2
    exit 1
    ;;
esac
