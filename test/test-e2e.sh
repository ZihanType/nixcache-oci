#!/usr/bin/env bash
# 使用同一测试工具，每组测试独立启动回环 GHCR。
set -euo pipefail
cd "$(dirname "$0")/.."
# 本项目的 Home Manager 包装器在 build --offline 前也会刷新个人代理。
# 只在前 512 字节中识别两行的启动脚本，避免扫描整个二进制。
# eval 直接透传，读取包装器选择的原生 Nix，普通安装保持原有 PATH。
if head -c 512 "$(type -P nix)" | LC_ALL=C grep -aFq -- '-nix-cache-control --nix '; then
  native_nix=$(nix eval --offline --impure --raw --extra-experimental-features nix-command \
    --expr 'builtins.getEnv "NIXCACHE_REAL_NIX"')
  if [[ $native_nix != /*/nix || ! -x $native_nix || $native_nix -ef $(type -P nix) ]]; then
    echo '请把未包装的 Nix 所在目录放在 PATH 首位再运行回环测试。' >&2
    exit 1
  fi
  export PATH="${native_nix%/*}:$PATH"
fi
if [[ -z ${NIXCACHE_BIN:-} ]]; then
  cargo build --locked -p nixcache --features test-ghcr
  target=$(cargo metadata --locked --no-deps --format-version=1 | jq -r .target_directory)
  # 多个工作树共享编译目录，整轮测试固定使用刚构建的独立副本。
  tool_dir=$(mktemp -d)
  export NIXCACHE_BIN="$tool_dir/nixcache"
  cp "$target/debug/nixcache" "$NIXCACHE_BIN"
  trap 'rm -f "$NIXCACHE_BIN" && rmdir "$tool_dir"' EXIT
fi
[[ $("$NIXCACHE_BIN" --version) == *test-ghcr* ]]
check_build() {
  for suite in build-notifications streaming stream-faults stream-pressure capture-query capture-order stream-proofs capture-siblings; do
    python3 test/cache-e2e.py "$NIXCACHE_BIN" "--$suite"
  done
}
case ${1:-} in
  --rebuild|--isolation|--retention|--publication|--personal)
    python3 test/cache-e2e.py "$NIXCACHE_BIN" "$1"
    exit 0 ;;
  --build)
    check_build
    exit 0 ;;
  --ghcr-snapshot|'') ;;
  *) echo "未知的回环测试组" >&2; exit 2 ;;
esac
bash test/test-ghcr-config.sh "$NIXCACHE_BIN"
python3 test/cache-e2e.py "$NIXCACHE_BIN" --package-only
python3 test/cache-e2e.py "$NIXCACHE_BIN" --ghcr-snapshot
if [[ ${1:-} == --ghcr-snapshot ]]; then
  exit 0
fi
python3 test/cache-e2e.py "$NIXCACHE_BIN" --personal
check_build
python3 test/cache-e2e.py "$NIXCACHE_BIN" --publication
python3 test/cache-e2e.py "$NIXCACHE_BIN" --retention
python3 test/cache-e2e.py "$NIXCACHE_BIN" --isolation
python3 test/cache-e2e.py "$NIXCACHE_BIN" --rebuild
