#!/usr/bin/env bash
# CI 的缓存读取只经过回环地址，签名私钥与作业令牌分别使用独立通道。
# shellcheck source=actions/runtime.sh
source "${BASH_SOURCE[0]%/*}/../runtime.sh"

: "${RUNNER_TEMP:?需要 Runner 临时目录}"
port=${PORT:?}
[[ "$port" =~ ^[1-9][0-9]{0,4}$ && "$port" -le 65535 ]] || { echo '无效的代理端口' >&2; exit 1; }
proxy_url="http://127.0.0.1:$port"
state="$RUNNER_TEMP/nixcache-proxy.pid"
log="$RUNNER_TEMP/nixcache-proxy.log"
session="$RUNNER_TEMP/nixcache-build"

drain_proxy() {
  if [[ -s "$session/drained.json" ]]; then
    # capture 已排空时不再尝试连接已经关闭的构建通道。
    jq -e '.rejected == 0' "$session/drained.json" >/dev/null
  else
    nixcache build-drain --build-session "$session"
  fi
}

stop_proxy() {
  if [[ -f "$state" ]]; then
    while IFS= read -r pid; do
      if [[ "$pid" =~ ^[0-9]+$ ]]; then
        kill "$pid" 2>/dev/null || true
        # run 模式是当前 shell 的子进程；跨 step 的 start/stop 无需 wait。
        wait "$pid" 2>/dev/null || true
      fi
    done < "$state"
    rm -f "$state"
  fi
}

wait_for_proxy() {
  local process_id="$1" url="$2"
  # 生产快照验签与本地派生图登记可能较慢，给冷启动最多五分钟。
  for _ in {1..300}; do
    if ! kill -0 "$process_id" 2>/dev/null; then
      echo '缓存代理在就绪前退出。' >&2
      return 1
    fi
    if curl --silent --fail --max-time 1 "$url/nix-cache-info" | tr -d '\r' | grep -qx 'StoreDir: /nix/store'; then return; fi
    sleep 1
  done
  echo '等待缓存代理就绪超时。' >&2
  return 1
}

proxy_timing() {
  if [[ -n "$BUILD_TARGETS" && "$OBSERVE" == true ]]; then
    node "${BASH_SOURCE[0]%/*}/../report/stage.mjs" proxy "$1" 0 ||
      echo '::warning::无法记录代理启动耗时。'
  fi
}

start_proxy() {
  local mode=${1:-start}
  : "${CACHE_TOKEN:?需要 github-token}" "${CACHE_REPO:?需要 repo}" "${PUBLIC_KEY:?需要 public-key}"
  if [[ -f "$state" ]] || curl --silent --fail --max-time 1 "$proxy_url/nix-cache-info" > /dev/null 2>&1; then
    echo '已有缓存代理或回环端口被占用，拒绝复用未知进程。' >&2
    exit 1
  fi
  umask 077
  # start、preload 和单命令会话都只在本作业的私有目录复用验过摘要的不可变层。
  mkdir -p "$RUNNER_TEMP/nixcache-metadata"
  local args=(--repo "$CACHE_REPO" --public-key "$PUBLIC_KEY" --github-token-file /dev/fd/8
    --metadata-cache-dir "$RUNNER_TEMP/nixcache-metadata" --listen 127.0.0.1 --port "$port" --upstream "$UPSTREAM")
  if [[ -n "$BUILD_TARGETS" ]]; then
    if [[ "$mode" == preload ]]; then
      : "${BUILD_TARGETS_SHA256_FILE:?预加载需要目标清单摘要文件路径}"
      [[ ! -e "$BUILD_TARGETS" && ! -e "$BUILD_TARGETS_SHA256_FILE" ]] || return 1
    fi
    if [[ ( "$mode" != preload && ! -s "$BUILD_TARGETS" ) || ! -s "$INPUT_ID_FILE" ]]; then
      echo '启用构建通知需要同时提供本轮目标清单和输入标识文件。' >&2
      return 1
    fi
    : "${SIGNING_KEY:?启用后台上传需要签名密钥}" "${SYSTEM:?需要构建平台}"
    mkdir -p "$RUNNER_TEMP/nixcache-uploads"
    args+=(--diagnostic-output "$RUNNER_TEMP/nixcache-proxy.private" --receipt-ttl-hours "$RECEIPT_TTL_HOURS" --build-targets "$BUILD_TARGETS" --build-session "$session" --signing-key-stdin
      --input-id-file "$INPUT_ID_FILE" --system "$SYSTEM"
      --run-repository "${GITHUB_REPOSITORY:?}" --run-id "${GITHUB_RUN_ID:?}" --run-attempt "${GITHUB_RUN_ATTEMPT:?}"
      --job "${GITHUB_JOB:?}" --runner-name "${RUNNER_NAME:?}" --runner-os "${RUNNER_OS:?}" --runner-arch "${RUNNER_ARCH:?}"
      --private-metrics --upload-journal "$RUNNER_TEMP/nixcache-uploads/stream.jsonl")
    if [[ -n "$BUILD_TARGETS_SHA256_FILE" ]]; then
      args+=(--build-targets-sha256-file "$BUILD_TARGETS_SHA256_FILE")
    fi
    if [[ "$OBSERVE" == true ]]; then args+=(--operations "$RUNNER_TEMP/operations.private"); fi
  elif [[ -n "$SIGNING_KEY$INPUT_ID_FILE$BUILD_TARGETS_SHA256_FILE$SYSTEM" ]]; then
    echo '只读代理不能接收签名密钥或构建参数。' >&2
    return 1
  fi
  proxy_timing start
  nixcache proxy "${args[@]}" 8<<<"$CACHE_TOKEN" <<<"$SIGNING_KEY" > "$log" 2>&1 &
  backend_pid=$!
  printf '%s\n' "$backend_pid" > "$state"
  if [[ "$mode" == preload ]]; then return 0; fi
  ready_proxy
}

ready_proxy() {
  local backend_pid
  backend_pid=$(<"$state")
  [[ "$backend_pid" =~ ^[0-9]+$ ]] || return 1
  if wait_for_proxy "$backend_pid" "$proxy_url"; then
    # 构建代理已复核快照，不能用普通代理的刷新结果替代钩子。
    if [[ -n "$BUILD_TARGETS" && -s "$session/hook" ]] ||
      { [[ -z "$BUILD_TARGETS" ]] &&
        curl --silent --fail --max-time 120 --request POST "$proxy_url/_refresh" >/dev/null; }; then
      proxy_timing end
      return
    fi
    stop_proxy
    echo '无法刷新全局索引，请检查缓存初始化和读取权限。' >&2
    return 1
  fi
  stop_proxy
  return 1
}

case "${1-}" in
  preload) : "${BUILD_TARGETS:?}"; start_proxy preload ;;
  ready) : "${BUILD_TARGETS:?}"; ready_proxy ;;
  start) start_proxy ;;
  drain) drain_proxy ;;
  stop)
    status=0
    if [[ -s "$session/hook" && -f "$state" ]]; then drain_proxy || status=$?; fi
    stop_proxy
    exit "$status"
    ;;
  run)
    shift
    [[ $# -gt 0 ]] || { echo '缺少代理会话内执行的命令。' >&2; exit 1; }
    start_proxy
    trap stop_proxy EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    # 递归闭包会同时查询大量元数据，libcurl 将连接队列等待也计入连接超时。
    # 命令会话保留原有配置，给排队连接最多两分钟；并发上限和空闲超时不变。
    export NIX_CONFIG="${NIX_CONFIG-}"$'\nconnect-timeout = 120\nnarinfo-cache-negative-ttl = 0'
    status=0
    "$@" || status=$?
    if [[ -n "$BUILD_TARGETS" ]]; then drain_proxy; fi
    exit "$status"
    ;;
  *) echo '用法：proxy-session.sh preload|ready|start|drain|stop|run <命令及参数>' >&2; exit 1 ;;
esac
