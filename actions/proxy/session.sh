#!/usr/bin/env bash
# Shell 只映射 Runner 参数、创建凭据描述符并启动跨步骤存活的后台进程。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"

mode=${1:?}
shift
control=(proxy-session --directory "${RUNNER_TEMP:?}" --port "${PORT:?}"
  --diagnostic-output "$RUNNER_TEMP/nixcache-proxy-control.private")
build=()
if [[ -n "${BUILD_TARGETS-}" ]]; then build+=(--build-targets "$BUILD_TARGETS"); fi

if [[ -n "${BUILD_TARGETS-}" && "${OBSERVE-}" == true ]]; then
  control+=(--run-attempt "${GITHUB_RUN_ATTEMPT:?}")
fi

case "$mode" in
  drain|stop) exec nixcache "${control[@]}" "$mode" ;;
  ready) exec nixcache "${control[@]}" ready "${build[@]}" ;;
  start|preload|run) ;;
  *) exec nixcache "${control[@]}" "$mode" ;;
esac

prepare=(prepare "${build[@]}")
if [[ "$mode" == preload ]]; then prepare+=(--preload); fi
if [[ -n "$BUILD_TARGETS_SHA256_FILE" ]]; then prepare+=(--digest "$BUILD_TARGETS_SHA256_FILE"); fi
if [[ -n "$INPUT_ID_FILE" ]]; then prepare+=(--input "$INPUT_ID_FILE"); fi
if [[ -n "$SYSTEM" ]]; then prepare+=(--system); fi
if [[ -n "$SIGNING_KEY" ]]; then prepare+=(--signing); fi
nixcache "${control[@]}" "${prepare[@]}"

args=(--repo "${CACHE_REPO:?}" --public-key "${PUBLIC_KEY:?}" --github-token-file /dev/fd/8
  --ci-directory "$RUNNER_TEMP" --diagnostic-output "$RUNNER_TEMP/nixcache-proxy.private"
  --metadata-cache-dir "$RUNNER_TEMP/nixcache-metadata" --listen 127.0.0.1 --port "$PORT" --upstream "$UPSTREAM")
if [[ -n "$BUILD_TARGETS" ]]; then
  args+=("${build[@]}" --receipt-ttl-hours "${RECEIPT_TTL_HOURS:?}" --build-session "$RUNNER_TEMP/nixcache-build"
    --signing-key-stdin --input-id-file "$INPUT_ID_FILE" --system "$SYSTEM"
    --run-repository "${GITHUB_REPOSITORY:?}" --run-id "${GITHUB_RUN_ID:?}" --run-attempt "${GITHUB_RUN_ATTEMPT:?}"
    --job "${GITHUB_JOB:?}" --runner-name "${RUNNER_NAME:?}" --runner-os "${RUNNER_OS:?}" --runner-arch "${RUNNER_ARCH:?}"
    --private-metrics --upload-journal "$RUNNER_TEMP/nixcache-uploads/stream.jsonl")
  if [[ -n "$BUILD_TARGETS_SHA256_FILE" ]]; then args+=(--build-targets-sha256-file "$BUILD_TARGETS_SHA256_FILE"); fi
  if [[ "$OBSERVE" == true ]]; then args+=(--operations "$RUNNER_TEMP/operations.private"); fi
fi

nixcache proxy "${args[@]}" 8<<<"${CACHE_TOKEN:?}" <<<"$SIGNING_KEY" > "$RUNNER_TEMP/nixcache-proxy.log" 2>&1 &
pid=$!
case "$mode" in
  preload) exec nixcache "${control[@]}" preload --pid "$pid" "${build[@]}" ;;
  run) exec nixcache "${control[@]}" run --pid "$pid" "${build[@]}" -- "$@" ;;
  start) exec nixcache "${control[@]}" start --pid "$pid" "${build[@]}" ;;
esac
