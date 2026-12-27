# shellcheck shell=bash
# 由原有 Action 在独立 shell 中调用，失败或重试也记录已发送的请求。
measure_stage() {
  [[ "${NIXCACHE_OBSERVE:-}" == true ]] || return 0
  measured_stage=$1
  export NIXCACHE_OPERATIONS="$RUNNER_TEMP/$measured_stage.private"
  stage_event start
  trap 'stage_event end "$?"' EXIT
}

stage_event() {
  env -u GITHUB_TOKEN -u GH_TOKEN -u NIXCACHE_ARTIFACT_KEY -u NIXCACHE_INPUT_ID \
    node "$GITHUB_ACTION_PATH/../report/stage.mjs" "$measured_stage" "$@" ||
    echo '::warning::未取得阶段计量。'
}
