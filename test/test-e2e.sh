#!/usr/bin/env bash
# 使用同一测试工具，每组测试独立启动回环 GHCR。
set -euo pipefail
cd "$(dirname "$0")/.."
# 回环测试只使用原生 Nix，避免 build --offline 触发用户的常驻代理。
native_nix=$(bash nix/native-nix.sh)
export PATH="${native_nix%/*}:$PATH"
binary=''
if [[ ${1:-} == --binary ]]; then
  binary=${2:?需要指定回环测试工具}
  shift 2
fi
if [[ -z $binary ]]; then
  cargo build --locked -p nixcache --features test-ghcr
  target=$(cargo metadata --locked --no-deps --format-version=1 | jq -r .target_directory)
  # 多个工作树共享编译目录，整轮测试固定使用刚构建的独立副本。
  tool_dir=$(mktemp -d)
  binary="$tool_dir/nixcache"
  cp "$target/debug/nixcache" "$binary"
  trap 'rm -f "$binary" && rmdir "$tool_dir"' EXIT
fi
[[ $("$binary" --version) == *test-ghcr* ]]
check_terminal() {
  python3 test/terminal_input.py "$binary"
  python3 test/cache-e2e.py "$binary" --personal
  python3 nix/tests/cache-control.py "$binary"
}
check_build() {
  python3 test/build_outcome.py "$binary"
  python3 test/github_delivery.py "$binary"
  for suite in build-notifications streaming stream-faults stream-pressure capture-query capture-order stream-proofs capture-siblings; do
    python3 test/cache-e2e.py "$binary" "--$suite"
  done
}
case ${1:-} in
  --terminal)
    check_terminal
    exit 0 ;;
  --rebuild|--isolation|--retention|--publication|--personal)
    python3 test/cache-e2e.py "$binary" "$1"
    exit 0 ;;
  --build)
    check_build
    exit 0 ;;
  --ghcr-snapshot|'') ;;
  *) echo "未知的回环测试组" >&2; exit 2 ;;
esac
if [[ ${1:-} == --ghcr-snapshot ]]; then
  python3 test/terminal_input.py "$binary"
else
  check_terminal
fi
bash test/test-ghcr-config.sh "$binary"
python3 test/cache-e2e.py "$binary" --package-only
python3 test/cache-e2e.py "$binary" --ghcr-snapshot
if [[ ${1:-} == --ghcr-snapshot ]]; then
  exit 0
fi
check_build
python3 test/cache-e2e.py "$binary" --publication
python3 test/cache-e2e.py "$binary" --retention
python3 test/cache-e2e.py "$binary" --isolation
python3 test/cache-e2e.py "$binary" --rebuild
