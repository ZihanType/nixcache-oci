#!/usr/bin/env bash
# 日常命令和引导共用同一套故障决策。兼容 macOS 自带 Bash 3.2。
set -euo pipefail
set +x
nix_bin=${NIXCACHE_REAL_NIX:-$(command -v nix)}
run_client() { "$nix_bin" "$@"; }

fail() { printf '%s\n' "$*" >&2; exit 1; }
ask() {
  [[ -t 0 ]] || fail "非交互模式缺少参数或缓存不可用，已停止。$1"
  printf '%s ' "$1" >&2
  IFS= read -r answer || exit 1
  [[ -n "$answer" ]] || exit 1
}
usage() {
  cat <<'HELP'
首次部署
  bash nix/bootstrap.sh --instance 注册名 --segments memory|disk --credentials stored|login|temporary
  磁盘模式还要指定 --partial-dir 绝对路径 --disk-limit-mib 总上限
  可选 --binary 本地程序 --project 配置目录 --private-only
  交互时可逐项填写，输入留空即停止。--list 列出实例。
日常使用
  nix_switch [--private-only]
  nix_cached_build [--private-only] [path:目录#构建目标]
  nix_cache_auth login|status|logout
  nix_cache_clean
HELP
}
project='' instance='' mode='' segments='' directory='' limit='' credentials='' binary='' profile='' target=''
private_only=no
while (( $# )); do
  case $1 in
    --help|-h) usage; exit 0 ;;
    bootstrap|switch|build) mode=$1 ;;
    --list) mode=list ;;
    --project) project=${2:?缺少项目目录}; shift ;;
    --profile-file) profile=${2:?缺少配置文件}; shift ;;
    --instance) instance=${2:?缺少注册名}; shift ;;
    --segments) segments=${2:?缺少分段方式}; shift ;;
    --partial-dir) directory=${2:?缺少分段目录}; shift ;;
    --disk-limit-mib) limit=${2:?缺少磁盘配额}; shift ;;
    --binary) binary=${2:?缺少程序路径}; shift ;;
    --credentials) credentials=${2:?缺少凭据方式}; shift ;;
    --private-only) private_only=yes ;;
    --nix) mode=raw; shift; break ;;
    path:*) [[ -z "$target" ]] || fail '请只指定一个目标'; target=$1 ;;
    *) fail "未知参数 $1" ;;
  esac
  shift
done

# 常用的构建、开发与运行命令走保护入口，其他子命令直接交还给 Nix。
if [[ $mode == raw ]]; then
  action='' skip=0
  for arg in "$@"; do
    # 例如 --store daemon 的值并非 daemon 子命令。仅解析命令前缀，不读取被运行程序的参数。
    if ((skip)); then skip=$((skip - 1)); continue; fi
    case "$arg" in
      --help|-h|--version) exec "$nix_bin" "$@" ;;
      --option|--arg|--argstr|--override-input) skip=2; continue ;;
      --store|--eval-store|--log-format|--system|--extra-experimental-features|--experimental-features|-I) skip=1; continue ;;
      -*) continue ;;
    esac
    case "$action $arg" in
      'flake check'|'profile install'|'profile add'|'profile upgrade') action=$arg; break ;;
      'flake '*|'profile '*) exec "$nix_bin" "$@" ;;
    esac
    case "$arg" in
      flake|profile) action=$arg ;;
      build|develop|shell|run|print-dev-env) action=$arg; break ;;
      eval|config|hash|store|daemon|path-info|log|registry|search|repl|copy) break ;;
    esac
  done
  case ${2:-} in
    --help|-h) exec "$nix_bin" "$@" ;;
  esac
  case "$action" in
    ''|flake|profile) exec "$nix_bin" "$@" ;;
  esac
fi
[[ -n $mode ]] || fail '缺少操作'
if [[ $mode != raw ]]; then
  project=$(cd "${project:?缺少项目目录}" && pwd -P)
  flake="path:$project"
  if [[ $mode == list || -z $instance ]]; then
    run_client eval --json "$flake#bootstrapTargets" --apply builtins.attrNames >&2
    if [[ $mode == list ]]; then exit 0; fi
    ask '选择实例注册名'
    instance=$answer
  fi
fi

# 配置只按数据读取，禁止将实例名和其他用户输入拼成可执行表达式。
if [[ -n $profile ]]; then
  settings=$(cat "$profile")
else
  settings=$(run_client eval --raw --file "$project/nixcache.nix" --apply '
    c: builtins.concatStringsSep "\n" [ c.repo c.publicKey c.upstream (toString c.port) (toString c.bootstrapPort) ]')
fi
{
  read -r repo; read -r key; read -r official; read -r service_port; read -r bootstrap_port
} <<< "$settings"
repo=$(printf '%s' "$repo" | tr '[:upper:]' '[:lower:]')
[[ $repo =~ ^[a-z0-9-]+/[a-z0-9_.-]+$ && $repo != */.. && $repo != */. ]] || fail '缓存仓库名无效'
[[ $service_port =~ ^[0-9]+$ && $bootstrap_port =~ ^[0-9]+$ && $service_port != "$bootstrap_port" ]] || fail '回环端口配置无效'
[[ $official == https://* && -n $key ]] || fail '缺少上游或可信公钥'
index="$HOME/.cache/nixcache-proxy/$repo"
port=$service_port
pid='' tmp=''
stop_proxy() {
  if [[ -n "$pid" ]]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    pid=
  fi
}
cleanup() {
  stop_proxy
  if [[ -n "$tmp" ]]; then
    for file in "$tmp/nixcache" "$tmp/nixcache-before-build"; do
      if [[ -f $file ]]; then rm -- "$file"; fi
    done
    rmdir "$tmp"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

start_proxy() {
  local -a args
  args=(proxy --personal --port "$port" --repo "$repo" --trusted-key "$key" --upstream "$official" --segments "$segments")
  if [[ $segments == disk ]]; then
    args+=(--partial-dir "$directory" --disk-limit-mib "$limit")
  fi
  case $credentials in
    login) "$tmp/nixcache" auth login --repo "$repo" || return 1 ;;
    temporary)
      [[ -t 0 ]] || fail '临时只读令牌须从交互终端隐藏输入'
      printf '请输入本次部署的只读令牌 ' >&2
      unset token
      IFS= read -rs token || exit 1
      printf '\n' >&2
      printf '%s\n' "$token" | "$tmp/nixcache" "${args[@]}" --token-stdin &
      pid=$!
      unset token ;;
  esac
  if [[ -z $pid ]]; then "$tmp/nixcache" "${args[@]}" & pid=$!; fi
  # 留出凭据库解锁及绑定时间，不能接管意外占用端口的服务。
  for ((i=0;i<100;i++)); do
    kill -0 "$pid" 2>/dev/null || return 1
    if [[ -s $netrc ]] && local_request /nix-cache-info >/dev/null; then return 0; fi
    sleep 0.1
  done
  return 1
}
local_request() {
  curl --disable --noproxy '*' -fsS --connect-timeout 2 --max-time 30 --netrc-file "$netrc" "$base$1" "${@:2}"
}
check_proxy() {
  [[ -r $netrc ]] || return 1
  local_request /_refresh -X POST >/dev/null || return 1
  local remote_key
  remote_key=$(local_request /public-key) || return 1
  [[ $remote_key == "$key" ]] || fail '生产公钥与项目信任不符，拒绝继续'
}
if [[ $mode == bootstrap ]]; then
  if [[ -z $segments ]]; then ask '分段方式 memory 或 disk'; segments=$answer; fi
  case $segments in
    disk)
      if [[ -z $directory ]]; then ask '分段目录的绝对路径'; directory=$answer; fi
      if [[ -z $limit ]]; then ask '所有未完成归档共用的上限，单位 MiB'; limit=$answer; fi
      [[ $directory == /* && $limit =~ ^[1-9][0-9]*$ ]] || fail '磁盘模式需要绝对路径和正整数配额' ;;
    memory) [[ -z $directory && -z $limit ]] || fail '进程内存模式不接受磁盘参数' ;;
    *) fail '分段方式必须是 memory 或 disk' ;;
  esac
  if [[ -z $credentials ]]; then ask '凭据方式 stored 已保存、login 保存到系统凭据库、temporary 仅本次'; credentials=$answer; fi
  case $credentials in stored|login|temporary) ;; *) fail '凭据方式无效' ;; esac
  port=$bootstrap_port
  tmp=$(mktemp -d)
  system=$(run_client eval --raw --impure --expr builtins.currentSystem)
  release=$(cd "$(dirname "$0")/.." && pwd -P)/release-manifest.json
  asset=$(RELEASE_MANIFEST="$release" SYSTEM_NAME="$system" run_client eval --impure --raw --expr '
    let
      manifest = builtins.fromJSON (builtins.readFile (builtins.getEnv "RELEASE_MANIFEST"));
      a = builtins.getAttr (builtins.getEnv "SYSTEM_NAME") manifest.nixcache; in a.url + "\n" + a.hash')
  { read -r url; read -r hash; } <<< "$asset"
  [[ $url == https://* && $hash == sha256-* ]] || fail '发行清单无效'
  if [[ -n $binary ]]; then
    cp "$binary" "$tmp/nixcache"
  else
    curl --disable --proto '=https' --proto-redir '=https' --retry 3 -fL "$url" -o "$tmp/nixcache"
  fi
  [[ $(run_client hash file --type sha256 --sri "$tmp/nixcache") == "$hash" ]] || fail '引导程序 SHA-256 校验失败'
  # 使用与声明式 fetchurl 相同的名称和扁平散列，切换时沿用已校验的二进制。
  run_client store add --mode flat --name "nixcache-$system" "$tmp/nixcache" >/dev/null
  chmod 700 "$tmp/nixcache"
  # 引导时系统代次尚未建立。临时钩子只固化可执行文件、端口及凭据文件路径。
  {
    printf '%s\n' '#!/bin/bash' 'set -eu'
    printf 'set -- %q %q %q\n' "$(command -v curl)" "$index/local-$port.netrc" "http://127.0.0.1:$port/_status"
    cat "$(dirname "$0")/before-build.sh"
  } > "$tmp/nixcache-before-build"
  chmod 700 "$tmp/nixcache-before-build"
  NIXCACHE_BUILD_CHECK=$(run_client store add --mode nar "$tmp/nixcache-before-build")
fi

base="http://127.0.0.1:$port"
netrc="$index/local-$port.netrc"
substituter=$base
if [[ $private_only == yes ]]; then substituter="$base/private"; fi
decision=proxy
choose() {
  printf '本地代理或私有索引不可用，已停止。请检查服务、凭据和网络。\n' >&2
  [[ -t 0 ]] || exit 1
  ask '输入 r 重试、c 只用官方缓存、b 官方缓存并允许本地编译，其他输入退出'
  case $answer in
    r)
      # 引导进程只在启动时读取凭据。重试必须让用户有机会修正无效的临时令牌。
      if [[ $mode == bootstrap ]]; then stop_proxy; fi
      decision=proxy ;;
    c) decision=copy ;;
    b) decision=build ;;
    *) exit 1 ;;
  esac
}

require_proxy() {
  while [[ $decision == proxy ]]; do
    if [[ $mode == bootstrap && ( -z $pid || ! -r $netrc ) ]]; then
      stop_proxy
      if ! start_proxy; then choose; continue; fi
    fi
    if check_proxy; then return 0; fi
    choose
  done
}

set_options() {
  # 全量覆盖替代源，防止宿主之前的额外缓存绕过当前选择。
  options="extra-experimental-features = nix-command flakes
require-sigs = true
fallback = false
accept-flake-config = false
extra-trusted-public-keys = $key"
  if [[ $decision == proxy ]]; then
    options="$options
substituters = $substituter
netrc-file = $netrc"
    if [[ -n ${NIXCACHE_BUILD_CHECK:-} ]]; then
      options="$options
pre-build-hook = $NIXCACHE_BUILD_CHECK"
    fi
  else
    options="$options
substituters = $official
netrc-file = /dev/null"
    if [[ $decision == copy ]]; then
      # max-jobs 不能覆盖 preferLocalBuild，构建钩子负责最后一道检查。
      options="$options
max-jobs = 0
sandbox = true
sandbox-fallback = false
builders =
allow-import-from-derivation = false
pre-build-hook = /usr/bin/false"
    fi
  fi
}
run_nix() {
  if [[ $mode == raw || $mode == build ]]; then
    NIX_CONFIG="${NIX_CONFIG:-}
$options" "$nix_bin" "$@"
  else
    sudo env "NIX_CONFIG=$options" "$nix_bin" "$@"
  fi
}

# 用户级替代源、netrc 和构建钩子都需要 daemon 的信任。检查本次实际使用的 store。
require_trust() {
  local store='' arg trust
  if [[ $mode == raw ]]; then
    while (( $# )); do
      arg=$1; shift
      case $arg in
        --store) store=${1:?缺少 store}; shift ;;
        --store=*) store=${arg#*=} ;;
        --option)
          if [[ ${1:-} == store ]]; then store=${2:?缺少 store}; fi
          shift 2 ;;
        --|-c|--command) break ;;
      esac
    done
  fi
  if [[ -n $store ]]; then
    trust=$(run_client store info --json --store "$store")
  else
    trust=$(run_client store info --json)
  fi
  [[ $trust =~ \"trusted\"[[:space:]]*:[[:space:]]*true ]] || fail 'Nix daemon 尚未信任当前用户，已停止。请核对 trusted-users、UID 和宿主 daemon 的配置是否已生效。'
}

if [[ $mode == raw || $mode == build ]]; then require_trust "$@"; fi
require_proxy
set_options
if [[ $mode != raw ]]; then
  # 从注册表取得切换应用、参数与目标，不按实例名或主机名分支。
  metadata=$(NIX_CONFIG="${NIX_CONFIG:-}
$options" INSTANCE_NAME="$instance" run_client eval --impure --raw "$flake#bootstrapTargets" --apply '
    targets: let t = builtins.getAttr (builtins.getEnv "INSTANCE_NAME") targets; in
      builtins.concatStringsSep "\n" ([t.system t.build t.outputName t.switchApp] ++ t.switchArgs)')
  switch_args=()
  {
    read -r platform; read -r attr; read -r output; read -r app
    while IFS= read -r line; do switch_args+=("$line"); done
  } <<< "$metadata"
  if [[ $mode != build ]]; then
    [[ $platform == "$(run_client eval --impure --raw --expr builtins.currentSystem)" ]] || fail '切换目标与本机 Nix 平台不符'
  fi
  target=${target:-"$flake#$attr"}
fi

copy_complete() {
  local out
  out=$(run_nix eval --raw "$1" --apply 'd: d.outPath') || return 1
  [[ $out == /nix/store/* ]] || return 1
  if ! run_nix path-info --offline --recursive "$out" >/dev/null 2>&1; then
    run_nix copy --from "$official" "$out" || return 1
  fi
  run_nix path-info --offline --recursive "$out" >/dev/null
}
prepare_copy() {
  if [[ $mode == raw ]]; then return; fi
  copy_complete "$target" || fail '官方缓存无法提供完整目标，未允许本地编译'
  if [[ $mode != build ]]; then
    copy_complete "$flake#packages.$platform.$app" || fail '缺少完整切换工具，已停止'
  fi
}
run_operation() {
  case $mode in
    raw) run_nix "$@" ;;
    build) run_nix build "$target" ;;
    switch|bootstrap) run_nix run "$flake#$app" -- "${switch_args[@]}" --flake "$flake#$output" ;;
  esac
}

# 读取项目或解析输入可能耗时，切换前再次确认代理仍在线。
if [[ $mode != raw ]]; then require_proxy; fi
while true; do
  set_options
  if [[ $decision == copy ]]; then prepare_copy; fi
  if run_operation "$@"; then break; else status=$?; fi
  # 刷新成功会清除本轮读取失败。先检查分片和归档状态，避免根索引可读时漏掉故障。
  if [[ $decision != proxy ]]; then exit "$status"; fi
  if state=$(local_request /_status); then
    [[ $state != *'"integrity_error":true'* ]] || fail '缓存内容校验失败，拒绝回源或编译'
    if [[ $state == *'"remote_connected":true'* ]] && check_proxy; then exit "$status"; fi
  fi
  printf '命令已返回错误。选择继续会重新执行本次命令。\n' >&2
  choose
  require_proxy
done

if [[ $mode == bootstrap ]]; then
  base="http://127.0.0.1:$service_port"
  netrc="$index/local-$service_port.netrc"
  # 最长等待两轮用户服务重启。临时凭据不会转移给常驻服务。
  for ((i=0;i<30;i++)); do
    if [[ -s $netrc ]] && check_proxy; then
      printf '常驻代理已验证，引导代理即将退出。\n' >&2
      exit 0
    fi
    if [[ $credentials == temporary ]]; then break; fi
    sleep 1
  done
  fail '系统已切换，常驻代理尚未就绪。登录实例账号后执行 nix_cache_auth login，再检查 nix_cache_auth status。'
fi
