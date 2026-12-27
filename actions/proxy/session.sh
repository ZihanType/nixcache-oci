#!/usr/bin/env bash
# CI 的缓存读取只经过回环地址，OCI 凭据由环境传给原生代理。
set -euo pipefail

: "${RUNNER_TEMP:?需要 Runner 临时目录}"
port=${NIXCACHE_PORT:-37515}
[[ "$port" =~ ^[1-9][0-9]{0,4}$ && "$port" -le 65535 ]] || { echo '无效的代理端口' >&2; exit 1; }
export NIXCACHE_PROXY_URL="http://127.0.0.1:$port"
state="$RUNNER_TEMP/nixcache-proxy.pid"
log="$RUNNER_TEMP/nixcache-proxy.log"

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
  # 启动后最多检查 30 秒，只请求回环地址。
  for _ in {1..30}; do
    if ! kill -0 "$process_id" 2>/dev/null; then break; fi
    if curl --silent --fail --max-time 1 "$url/nix-cache-info" | tr -d '\r' | grep -qx 'StoreDir: /nix/store'; then return; fi
    sleep 1
  done
  return 1
}

start_proxy() {
  : "${GITHUB_TOKEN:?需要 OCI 读取凭据}"
  : "${NIXCACHE_REPO:?需要 OCI 命名空间}"
  if [[ -f "$state" ]] || curl --silent --fail --max-time 1 "$NIXCACHE_PROXY_URL/nix-cache-info" > /dev/null 2>&1; then
    echo '已有缓存代理或回环端口被占用，拒绝复用未知进程。' >&2
    exit 1
  fi
  umask 077
  set --
  if [[ -n "${NIXCACHE_BUILD_TARGETS-}" || -n "${NIXCACHE_INPUT_ID_FILE-}" ]]; then
    if [[ ! -s "${NIXCACHE_BUILD_TARGETS-}" || ! -s "${NIXCACHE_INPUT_ID_FILE-}" ]]; then
      echo '启用构建通知需要同时提供本轮目标清单和输入标识文件。' >&2
      return 1
    fi
    NIXCACHE_INPUT_ID=$(<"$NIXCACHE_INPUT_ID_FILE")
    export NIXCACHE_BUILD_SESSION="$RUNNER_TEMP/nixcache-build"
    set -- --build-targets "$NIXCACHE_BUILD_TARGETS" --build-session "$NIXCACHE_BUILD_SESSION"
  fi
  NIXCACHE_INPUT_ID="${NIXCACHE_INPUT_ID-}" nixcache proxy --repo "$NIXCACHE_REPO" "$@" \
    --listen 127.0.0.1 --port "$port" --index-dir "$RUNNER_TEMP/nixcache-index" \
    --upstream "${NIXCACHE_PROXY_UPSTREAM-}" \
    > "$log" 2>&1 &
  backend_pid=$!
  printf '%s\n' "$backend_pid" > "$state"
  if wait_for_proxy "$backend_pid" "$NIXCACHE_PROXY_URL"; then
    if curl --silent --fail --max-time 120 --request POST "$NIXCACHE_PROXY_URL/_refresh" >/dev/null; then
      return
    fi
    stop_proxy
    echo '无法刷新全局索引，请检查缓存初始化和读取权限。' >&2
    return 1
  fi
  stop_proxy
  echo '缓存代理未能就绪，请查看 Runner 上的私有代理日志。' >&2
  return 1
}

case "${1-}" in
  start) start_proxy ;;
  stop) stop_proxy ;;
  run)
    shift
    [[ $# -gt 0 ]] || { echo '缺少代理会话内执行的命令。' >&2; exit 1; }
    start_proxy
    trap stop_proxy EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    # 递归闭包会同时查询大量元数据，libcurl 将连接队列等待也计入连接超时。
    # 命令会话保留原有配置，给排队连接最多两分钟；并发上限和空闲超时不变。
    export NIX_CONFIG="${NIX_CONFIG-}"$'\nconnect-timeout = 120'
    "$@"
    ;;
  *) echo '用法：proxy-session.sh start|stop|run <命令及参数>' >&2; exit 1 ;;
esac
