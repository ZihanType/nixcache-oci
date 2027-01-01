#!/usr/bin/env bash
# 常驻代理和临时代理共用同一套故障决策。兼容 macOS 自带 Bash 3.2。
set -euo pipefail
set +x
run_client() { "$nix_bin" "$@"; }

fail() { printf '%s\n' "$*" >&2; exit 1; }
ask() {
  [[ $non_interactive == no ]] || fail "非交互模式缺少参数或缓存不可用，已停止。$1"
  printf '%s ' "$1" >&2
  IFS= read -r answer </dev/tty || fail "无法从控制终端读取回答，已停止。"
  [[ -n "$answer" ]] || exit 1
}
credential_help() {
  cat <<'HELP'
请准备本机独立的 GitHub PAT，只授予 read:packages 权限。

  stored     读取系统凭据库中已保存的 PAT，保留现有代理会话。
  login      隐藏输入 PAT，验证后写入系统凭据库。
             会撤销旧代理会话，可能中断正在进行的下载。
  temporary  隐藏输入 PAT，仅供本次临时代理使用，不写入系统凭据库。
             常驻代理仍需单独配置凭据。
HELP
}
usage() {
  cat <<'HELP'
  nixcache exec [缓存参数] -- 命令 [参数...]
  nixcache exec-temporary [缓存参数] --segments memory|disk --credentials stored|login|temporary -- 命令 [参数...]
  未安装用户模块时用 bash nix/exec-temporary.sh --config /绝对路径/缓存配置.nix 代替 nixcache exec-temporary。
  源码入口可用 --native-nix 指定原生 Nix 可执行文件的绝对路径。
  磁盘模式还要指定 --partial-dir 绝对路径 --disk-limit-mib 总上限 --partial-ttl-hours 闲置保留小时数。
  临时代理自动复用与发行清单匹配的本地程序，也可用 --binary 指定。
  --wait-for-service 在完成后检查常驻服务。
  --private-only 禁止官方回源，故障时只能重试或退出。
  --non-interactive 禁止交互授权和故障菜单，临时代理只允许 --credentials stored。
  --snapshot-digest sha256:... 仅用于临时代理，固定生产清单并核对代理状态。
  其他参数有 --sudo、--require 构建目标（仅复制模式下预取，可重复）。
  交互时可逐项填写，输入留空即停止。
HELP
  credential_help
}
mode='' segments='' directory='' limit='' ttl='' credentials='' binary='' profile='' config=''
nix_bin='' installed=''
private_only=no privileged=no wait_for_service=no non_interactive=no snapshot_digest=''
required=()
while (( $# )); do
  case $1 in
    --help|-h) usage; exit 0 ;;
    exec-temporary|exec) [[ -z $mode ]] || fail '只能指定一个操作'; mode=$1 ;;
    --profile-file|--config)
      [[ -z $profile && -z $config ]] || fail '只能指定一份缓存配置'
      if [[ $1 == --config ]]; then config=${2:?缺少缓存配置}; else profile=${2:?缺少配置文件}; fi
      shift ;;
    --native-nix)
      [[ -z $nix_bin ]] || fail '只能指定一个原生 Nix'
      nix_bin=${2:?缺少原生 Nix 路径}; shift ;;
    --segments) segments=${2:?缺少分段方式}; shift ;;
    --partial-dir) directory=${2:?缺少分段目录}; shift ;;
    --disk-limit-mib) limit=${2:?缺少磁盘配额}; shift ;;
    --partial-ttl-hours) ttl=${2:?缺少保留时间}; shift ;;
    --binary) binary=${2:?缺少程序路径}; shift ;;
    --credentials)
      [[ -z $credentials ]] || fail '只能指定一种凭据方式'
      credentials=${2:?缺少凭据方式}; shift ;;
    --wait-for-service) wait_for_service=yes ;;
    --private-only) private_only=yes ;;
    --non-interactive) non_interactive=yes ;;
    --snapshot-digest) snapshot_digest=${2:?缺少生产清单摘要}; shift ;;
    --sudo) privileged=yes ;;
    --require) required+=("${2:?缺少构建目标}"); shift ;;
    --nix) [[ -z $mode ]] || fail '操作冲突'; mode=raw; shift; break ;;
    --) shift; break ;;
    *) fail "未知参数 $1" ;;
  esac
  shift
done
[[ -n $mode ]] || fail '缺少操作'
if [[ $mode != raw ]]; then
  [[ -n ${1:-} ]] || fail '请在 -- 后指定命令'
  if [[ $mode != exec-temporary && ( -n $segments$directory$limit$ttl$credentials$binary$snapshot_digest || $wait_for_service == yes ) ]]; then
    fail '临时代理参数仅用于 exec-temporary'
  fi
  [[ -z $snapshot_digest || $snapshot_digest =~ ^sha256:[0-9a-f]{64}$ ]] || fail '生产清单摘要无效'
  if [[ $non_interactive == yes && $mode == exec-temporary && $credentials != stored ]]; then
    fail '无交互临时代理只允许 --credentials stored'
  fi
fi

# 用户模块将当前代次的公开配置和工具路径写入同一份文件。源码入口从本次源码取清单与钩子。
if [[ -n $profile ]]; then
  [[ -z $nix_bin ]] || fail '--native-nix 仅用于源码入口'
  settings=$(cat "$profile")
  {
    read -r repo; read -r key; read -r official; read -r service_port; read -r temporary_port
    read -r nix_bin; read -r release; read -r hook_source; read -r installed
  } <<< "$settings"
else
  [[ -n $config && -f $config ]] || fail '请用 --config 指定缓存配置文件'
  dir=$(cd "$(dirname "$0")" && pwd -P)
  release=$dir/../release-manifest.json
  hook_source=$dir/before-build.sh
  if [[ -z $nix_bin ]]; then nix_bin=$(bash "$dir/native-nix.sh"); fi
fi
[[ $nix_bin == /* && -f $nix_bin && -x $nix_bin ]] || fail '原生 Nix 必须是可执行文件的绝对路径'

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
# 只读取缓存连接与信任信息。命令及其参数保持原有边界，禁止拼接成脚本文本。
if [[ -z $profile ]]; then
  settings=$(run_client eval --raw --file "$config" --apply '
    c: builtins.concatStringsSep "\n" [ c.repo c.publicKey c.upstream (toString c.port) (toString c.temporaryPort) ]')
  {
    read -r repo; read -r key; read -r official; read -r service_port; read -r temporary_port
  } <<< "$settings"
fi
repo=$(printf '%s' "$repo" | tr '[:upper:]' '[:lower:]')
[[ $repo =~ ^[a-z0-9-]+/[a-z0-9_.-]+$ && $repo != */.. && $repo != */. ]] || fail '缓存仓库名无效'
[[ $service_port =~ ^[0-9]+$ && $temporary_port =~ ^[0-9]+$ && $service_port != "$temporary_port" ]] || fail '回环端口配置无效'
[[ $official == https://* && -n $key ]] || fail '缺少上游或可信公钥'
index="$HOME/.cache/nixcache-proxy/$repo"
port=$service_port
pid='' tmp='' active=no
close_run() {
  if [[ $active == yes ]]; then
    local_request /_close -X DELETE --max-time 2 >/dev/null 2>&1 || true
    active=no
  fi
}
stop_proxy() {
  if [[ -n "$pid" ]]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    pid=
  fi
}
cleanup() {
  close_run
  stop_proxy
  if [[ -n "$tmp" ]]; then
    for file in "$tmp/nixcache" "$tmp/nixcache-before-build" "$tmp/ready" "$tmp/token-read"; do
      if [[ -f $file ]]; then rm -- "$file"; fi
    done
    rmdir "$tmp"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
# 每条命令有独立的读取状态，标识不含凭据，代理仍要求本机认证。
tmp=$(mktemp -d "${TMPDIR:-/tmp}/nixcache.XXXXXXXXXXXX")
run_id=${tmp##*.}

# EX_DATAERR 禁止降级。EX_IOERR 表示终端输入失败，和信号中止一样禁止继续读取菜单。
wait_for_exit() {
  local code=0
  wait "$pid" || code=$?
  pid=
  case $code in
    65) fail '缓存内容校验失败，拒绝回源或编译' ;;
    74) exit "$code" ;;
  esac
  if ((code > 128)); then exit "$code"; fi
  return "$code"
}
start_proxy() {
  local -a args
  args=(proxy --personal --port "$port" --repo "$repo" --public-key "$key" --upstream "$official" --segments "$segments")
  if [[ $non_interactive == yes ]]; then args+=(--non-interactive); fi
  if [[ -n $snapshot_digest ]]; then args+=(--snapshot-digest "$snapshot_digest"); fi
  if [[ $segments == disk ]]; then
    args+=(--partial-dir "$directory" --disk-limit-mib "$limit" --partial-ttl-hours "$ttl")
  fi
  rm -f -- "$tmp/ready" "$tmp/token-read" || fail "无法清理上次启动标记"
  args+=(--ready-file "$tmp/ready")
  case $credentials in
    login)
      # wait 允许包装器单独收到中止信号时唤醒并清理正在读控制终端的子进程。
      "$tmp/nixcache" auth login --repo "$repo" --public-key "$key" </dev/null &
      pid=$!
      if wait_for_exit; then
        # 已保存的凭据可直接重试，避免再次撤销其他客户端会话。
        credentials=stored
      else
        return 1
      fi ;;
    temporary)
      "$tmp/nixcache" "${args[@]}" --github-token-tty --token-read-file "$tmp/token-read" </dev/null &
      pid=$!
      # 用户输入没有超时限制。代理恢复终端前，不能让故障菜单也来读取它。
      while [[ ! -f $tmp/token-read ]]; do
        kill -0 "$pid" 2>/dev/null || { wait_for_exit; return 1; }
        sleep 0.1
      done ;;
  esac
  if [[ -z $pid ]]; then "$tmp/nixcache" "${args[@]}" --github-token-stored & pid=$!; fi
  # 与 CI 刷新超时一致，给完整索引验签留出两分钟。不能接管意外占用端口的服务。
  for ((i=0;i<1200;i++)); do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait_for_exit; return 1
    fi
    if [[ -f $tmp/ready && -s $netrc ]] && base="$origin" local_request /nix-cache-info >/dev/null; then
      kill -0 "$pid" 2>/dev/null || { wait_for_exit; return 1; }
      return 0
    fi
    sleep 0.1
  done
  return 1
}
local_request() {
  curl --disable --noproxy '*' --fail-with-body -sS --connect-timeout 2 --max-time 30 --netrc-file "$netrc" "$base$1" "${@:2}"
}
inspect_status() {
  local code=0
  if [[ $mode != exec-temporary ]]; then
    set -- "$@" --failure-directory "${XDG_STATE_HOME:-$HOME/.local/state}/nixcache-proxy/$repo/diagnostics"
  fi
  "$checker" proxy-status "$@" || code=$?
  if ((code == 65)); then fail '缓存内容校验失败，拒绝回源或编译'; fi
  return "$code"
}
read_status() {
  local state
  if ! state=$(local_request /_status); then
    if [[ "${1:-}" == --interactive-success ]]; then
      printf '警告，命令已成功，旧代理已退出或不可达，无法核实本次读取。不会重放。\n' >&2
      return 0
    fi
    return 1
  fi
  if [[ -n $snapshot_digest ]]; then
    inspect_status --snapshot-digest "$snapshot_digest" <<<"$state"
  else
    inspect_status "$@" <<<"$state"
  fi
}
check_proxy() {
  [[ -r $netrc ]] || return 1
  local remote_key refresh
  # 即使代理在刷新失败后退出，也不能遗失已经收到的完整性错误。
  if ! refresh=$(local_request /_refresh -X POST); then
    if [[ -n $refresh ]]; then
      inspect_status --refresh-failure <<<"$refresh" || return 1
    else
      read_status || return 1
    fi
    return 1
  fi
  if ! remote_key=$(local_request /public-key); then
    read_status || true
    return 1
  fi
  [[ $remote_key == "$key" ]] || fail '生产公钥与项目信任不符，拒绝继续'
  if [[ -n $snapshot_digest ]]; then
    read_status || return 1
  fi
}
# 与原生程序的 NonZeroU32 一致，先限制位数再作整数比较。
positive_u32() {
  [[ $1 =~ ^[1-9][0-9]{0,9}$ ]] && (( $1 <= 4294967295 ))
}
if [[ $mode == exec-temporary ]]; then
  if [[ -z $segments ]]; then ask '分段方式 memory 或 disk'; segments=$answer; fi
  case $segments in
    disk)
      if [[ -z $directory ]]; then ask '分段目录的绝对路径'; directory=$answer; fi
      if [[ -z $limit ]]; then ask '所有未完成归档共用的上限，单位 MiB'; limit=$answer; fi
      if [[ -z $ttl ]]; then ask '闲置残片保留时间，单位小时'; ttl=$answer; fi
      [[ $directory == /* ]] || fail '分段目录必须是绝对路径'
      if ! positive_u32 "$limit" || ! positive_u32 "$ttl"; then
        fail '磁盘配额和保留时间必须是 1 到 4294967295 的整数'
      fi ;;
    memory) [[ -z $directory && -z $limit && -z $ttl ]] || fail '进程内存模式不接受磁盘参数' ;;
    *) fail '分段方式必须是 memory 或 disk' ;;
  esac
  if [[ -z $credentials ]]; then
    credential_help >&2
    ask '请输入凭据方式 stored、login 或 temporary'
    credentials=$answer
  fi
  case $credentials in stored|login|temporary) ;; *) fail '凭据方式无效' ;; esac
  port=$temporary_port
  [[ -f $release && -r $release ]] || fail '发行清单不可读'
  # shellcheck disable=SC2016 # 插值由 Nix 执行，-I 显式提供当前版本的清单路径。
  asset=$(run_client eval --impure --raw -I "nixcache-manifest=$release" --expr '
    let
      manifest = builtins.fromJSON (builtins.readFile <nixcache-manifest>);
      system = builtins.currentSystem;
      a = builtins.getAttr system manifest.nixcache;
    in
      assert builtins.match "[0-9a-f]{40}" manifest.version != null;
      assert builtins.match "[0-9]+[.][0-9]+[.][0-9]+" manifest.release != null;
      assert a.url == "https://github.com/ZihanType/nixcache-oci/releases/download/bin-${manifest.version}/nixcache-${system}";
      assert builtins.match "sha256-[A-Za-z0-9+/]{43}=" a.hash != null;
      builtins.concatStringsSep "\n" [ system a.url a.hash manifest.release ]') || fail '发行清单无效'
  { read -r system; read -r url; read -r hash; read -r version; } <<< "$asset"
  # 先查 fetchurl 的本地固定输出。原始文件被回收后，包装器仍可能引用同版安装包。
  if [[ -z $binary ]]; then
    if cached=$(nix-store --print-fixed-path sha256 "$hash" "nixcache-$system" 2>/dev/null) &&
       [[ -f $cached ]] && run_client path-info --offline "$cached" >/dev/null 2>&1; then
      binary=$cached
    else
      if [[ -z $profile ]]; then
        # 仅将包装器提供的路径作为候选，仍需核对发行清单。
        installed=$(nix --nixcache-tool-path 2>/dev/null) || installed=
      fi
      for candidate in "$installed" "$(command -v nixcache || true)"; do
        if [[ -f $candidate ]] && [[ $(run_client hash file --type sha256 --sri "$candidate") == "$hash" ]]; then
          binary=$candidate
          break
        fi
      done
    fi
  fi
  if [[ -n $binary ]]; then
    cp "$binary" "$tmp/nixcache"
  else
    curl --disable --proto '=https' --proto-redir '=https' --retry 3 -fL "$url" -o "$tmp/nixcache"
  fi
  [[ $(run_client hash file --type sha256 --sri "$tmp/nixcache") == "$hash" ]] || fail '临时代理程序 SHA-256 校验失败'
  chmod 700 "$tmp/nixcache"
  [[ $("$tmp/nixcache" --version) == "nixcache $version" ]] || fail '临时代理程序版本不符'
  # 使用与声明式 fetchurl 相同的名称和扁平散列，后续安装沿用已校验的二进制。
  run_client store add --mode flat --name "nixcache-$system" "$tmp/nixcache" >/dev/null
fi

# 源码入口下 -- 后的命令也应解析到原生 Nix，避免重新经过常驻代理。
export PATH="${nix_bin%/*}:$PATH"

checker=$installed
if [[ $mode == exec-temporary ]]; then checker="$tmp/nixcache"; fi
origin="http://127.0.0.1:$port"
base="$origin/_runs/$run_id"
netrc="$index/local-$port.netrc"
substituter=$base
if [[ $private_only == yes ]]; then substituter="$base/private"; fi

# 构建钩子由 daemon 执行，只固化本次命令的公开地址、程序及认证文件路径。
prepare_hook() {
  {
    printf '#!%s\nset -eu\n' "$BASH"
    printf 'set -- %q %q %q %q\n' "$(command -v curl)" "$netrc" "$base/_status" "$checker"
    cat "$hook_source"
  } > "$tmp/nixcache-before-build"
  chmod 700 "$tmp/nixcache-before-build"
  hook=$(run_client store add --mode nar "$tmp/nixcache-before-build")
  [[ -n $hook ]] || fail '未能准备缓存构建钩子'
}

decision=proxy
choose() {
  printf '本地代理或私有索引不可用，已停止。请检查服务、凭据和网络。\n' >&2
  [[ $non_interactive == no ]] || exit 1
  if [[ $private_only == yes ]]; then
    ask '输入 r 重试私有缓存，其他输入退出'
    [[ $answer == r ]] || exit 1
  else
    ask '输入 r 重试、c 只用官方缓存、b 官方缓存并允许本地编译，其他输入退出'
  fi
  close_run
  case $answer in
    r)
      # 临时代理进程只在启动时读取凭据。重试必须让用户有机会修正无效的临时令牌。
      if [[ $mode == exec-temporary ]]; then stop_proxy; fi
      decision=proxy ;;
    c) decision=copy ;;
    b) decision=build ;;
    *) exit 1 ;;
  esac
}

require_proxy() {
  while [[ $decision == proxy ]]; do
    if [[ $mode == exec-temporary && ( -z $pid || ! -r $netrc ) ]]; then
      stop_proxy
      if ! start_proxy; then choose; continue; fi
    fi
    active=yes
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
    prepare_hook
    options="$options
substituters = $substituter
netrc-file = $netrc
pre-build-hook = $hook"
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
# 仅显式选择提权时使用 sudo，避免把调用者的其他 Nix 配置和凭据交给 root。
run_command() {
  if [[ $privileged == yes ]]; then
    if [[ $non_interactive == yes ]]; then
      sudo -n env "NIX_CONFIG=$options" "$@"
    else
      sudo env "NIX_CONFIG=$options" "$@"
    fi
  else
    NIX_CONFIG="${NIX_CONFIG:-}
$options" "$@"
  fi
}

# 用户级替代源、netrc 和构建钩子都需要 daemon 的信任。检查本次实际使用的 store。
require_trust() {
  local store='' arg trust
  if [[ $mode == raw || ${1##*/} == nix ]]; then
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

if [[ $privileged != yes ]]; then require_trust "$@"; fi
if [[ $mode == raw ]]; then set -- "$nix_bin" "$@"; fi
require_proxy

copy_complete() {
  local out
  out=$(run_command "$nix_bin" eval --raw "$1" --apply 'd: d.outPath') || return 1
  [[ $out == /nix/store/* ]] || return 1
  if ! run_command "$nix_bin" path-info --offline --recursive "$out" >/dev/null 2>&1; then
    run_command "$nix_bin" copy --from "$official" "$out" || return 1
  fi
  run_command "$nix_bin" path-info --offline --recursive "$out" >/dev/null
}
# 仅复制时，调用者可以先要求若干个完整闭包，避免部分就绪时执行外部命令。
prepare_copy() {
  local target
  if (( ${#required[@]} == 0 )); then return 0; fi
  for target in "${required[@]}"; do
    copy_complete "$target" || fail "官方缓存无法提供完整目标 $target，未允许本地编译"
  done
}

while true; do
  set_options
  if [[ $decision == copy ]]; then prepare_copy; fi
  if run_command "$@"; then
    # 切换可重启常驻服务。成功命令不因旧服务关闭而重放，但已知校验错误必须停止。
    if [[ $decision == proxy ]]; then
      if [[ $non_interactive == no && -z $snapshot_digest ]]; then
        read_status --interactive-success || fail '命令已结束，代理返回的状态无效'
      else
        read_status || fail '命令已结束，无法核实本次代理状态'
      fi
    fi
    break
  else
    status=$?
  fi
  if [[ $decision != proxy ]]; then exit "$status"; fi
  if read_status && check_proxy; then exit "$status"; fi
  if [[ $non_interactive == yes || -n $snapshot_digest ]]; then exit "$status"; fi
  printf '命令已返回错误。选择继续会重新执行本次命令。\n' >&2
  choose
  require_proxy
done

close_run
if [[ $wait_for_service == yes ]]; then
  base="http://127.0.0.1:$service_port"
  netrc="$index/local-$service_port.netrc"
  # 最长等待两轮用户服务重启。临时凭据不会转移给常驻服务。
  for ((i=0;i<30;i++)); do
    if [[ -s $netrc ]] && check_proxy; then
      printf '常驻代理已验证，临时代理即将退出。\n' >&2
      exit 0
    fi
    if [[ $credentials == temporary ]]; then break; fi
    sleep 1
  done
  fail '命令已完成，常驻代理尚未就绪。请检查用户服务及凭据，必要时执行 nix_cache_auth login。'
fi
