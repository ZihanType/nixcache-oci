#!/usr/bin/env bash
# 回执平台可能比预期平台少，附件只按实际构建轮次命名，不取回执来源编号的最大值。
set -euo pipefail
umask 077
cd "$RUNNER_TEMP"
[[ "$ROUND" =~ ^[1-9][0-9]*$ ]] || exit 1
# shellcheck source=actions/report/stage.sh
source "$GITHUB_ACTION_PATH/../report/stage.sh"
if [[ "$RETRY" == true && "$ROUND" -lt "$GITHUB_RUN_ATTEMPT" ]]; then
  measure_stage restore
  bash "$GITHUB_ACTION_PATH/../restore-snapshot.sh" > snapshot-scope.json
elif [[ "$RETRY" == false && "$ROUND" == "$GITHUB_RUN_ATTEMPT" ]]; then
  measure_stage freeze
  nixcache snapshot freeze --input round.json --output snapshot.enc --reason "$REASON" --systems "$SYSTEMS"
  nixcache snapshot restore --input snapshot.enc --round "$ROUND" > snapshot-scope.json
else
  echo '::error::验收轮次与本次操作不符。'
  exit 1
fi
jq -er --argjson round "$ROUND" '
  select(.round == $round and (.level == "full" or .level == "light")) |
  select(.attempts | type == "object" and length > 0 and all(keys[]; test("^[a-z0-9_]+-[a-z0-9_]+$"))) |
  "round=\(.round)", "level=\(.level)", "systems=\(.attempts|keys|join(","))",
  "attempts=\(.attempts|tojson)", "failed=\(.failed)", "complete=\(.complete)", "frozen-at=\(.frozenAt)"
' snapshot-scope.json >> "$GITHUB_OUTPUT"
