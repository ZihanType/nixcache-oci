#!/usr/bin/env bash
# 只接受工作流从实际作业确认的来源尝试。首次提交必须先交付不可覆盖的加密计划。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"
run_context
cd "$RUNNER_TEMP"
if [[ "$OBSERVE" == true ]]; then
  mkdir -p nixcache-uploads
  printf '{"event":"journal","version":1}\n' > "$RUNNER_TEMP/nixcache-uploads/publish.jsonl"
fi
diagnosed inputs publication_command publication-inputs --round "$ROUND" --input-attempt "$INPUT_ATTEMPT" \
  --publish-job "$PUBLISH_JOB" --output-directory "$RUNNER_TEMP" --result-file "$GITHUB_OUTPUT" \
  --expect-systems "$EXPECT_SYSTEMS" --receipt-attempts "$RECEIPT_ATTEMPTS" "${context[@]}"
