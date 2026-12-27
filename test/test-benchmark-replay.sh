#!/usr/bin/env bash
# 在当前工作树的临时副本中逐项改动适配器，确认已验收的旧版测量不能沿用。
set -euo pipefail
cd "$(dirname "$0")/.."
report=$(realpath "$1")
baseline=$(realpath "$2")
binary=$(realpath "$3")
# 建立起点时全部路径首次上传，业务输入的变化率仍为零。
for variant in v12 candidate; do
  jq -e '.seed and .change == 0 and .uploaded == .paths + 1' "$report/$variant-seed-100/sample.json" >/dev/null
done
export NIXCACHE_BIN
NIXCACHE_BIN=$(realpath "${NIXCACHE_BIN:?需要对应的候选测试客户端}")
fixture=$(mktemp -d "$PWD/.replay-XXXXXX")
private=$(realpath "$(mktemp -d)")
trap 'rm -rf -- "$fixture" "$private"' EXIT
mkdir "$fixture/test"
cp test/{*.py,*.mjs,test-e2e.sh} "$fixture/test"
ln -s "$PWD/crates" "$fixture/crates"
replay_baseline() {
  bash "$fixture/test/test-e2e.sh" --benchmark "$private/report-$1" --baseline "$baseline" \
    --baseline-bin "$binary" --replay-from "$report" --reuse-baseline --sizes 100 --changes 0 --delays 0
}
replay_baseline unchanged
jq -e '.pairs == 1 and .results[0].reusedBaseline' "$private/report-unchanged/report.json" >/dev/null
for adapter in metadata-fixture.mjs streaming.py; do
  # 只改本次副本中的一份文件。无需改变其行为或重新部署。
  printf '\n' >> "$fixture/test/$adapter"
  if replay_baseline "$adapter" > "$private/output" 2>&1; then
    echo "$adapter 变更后仍沿用了旧样本" >&2
    exit 1
  fi
  grep -q '不能沿用旧版测量' "$private/output"
  cp "test/$adapter" "$fixture/test/$adapter"
done
