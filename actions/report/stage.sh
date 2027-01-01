# shellcheck shell=bash
# 计量文件仅交给本轮执行的命令，失败或重试也记录已发送的请求。
measure_stage() {
  measured_stage=$1
  if [[ "$OBSERVE" == true ]]; then
    stage_args+=(--operations "$RUNNER_TEMP/$measured_stage.private")
    stage_event start
    trap 'stage_event end "$?"' EXIT
  fi
}

stage_event() {
  diagnosed "$measured_stage-$1" nixcache stage --directory "$RUNNER_TEMP" --run-attempt "$GITHUB_RUN_ATTEMPT" \
    --run-repository "$GITHUB_REPOSITORY" --run-id "$GITHUB_RUN_ID" \
    --summary "$GITHUB_STEP_SUMMARY" "$measured_stage" "$@" ||
    echo '::warning::未取得阶段计量。'
}
