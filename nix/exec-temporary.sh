#!/usr/bin/env bash
# 首次安装的离线帮助、原生 Nix 定位与发行件校验。取得可信工具后直接交付原始参数。
set -euo pipefail
set +x
dir=$(cd "$(dirname "$0")" && pwd -P)
release=$dir/../release-manifest.json
run_client() { "$nix_bin" "$@"; }

fail() { printf '%s\n' "$*" >&2; exit 1; }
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

config='' binary='' nix_bin=''
args=()
while (( $# )); do
  case $1 in
    -h|--help) usage; exit 0 ;;
    --native-nix|--config|--binary)
      [[ -n ${2:-} ]] || fail "缺少 $1 参数值"
      case $1 in
        --native-nix) [[ -z $nix_bin ]] || fail '只能指定一个原生 Nix'; nix_bin=$2 ;;
        --config) [[ -z $config ]] || fail '只能指定一份配置'; config=$2 ;;
        --binary) [[ -z $binary ]] || fail '只能指定一个发行件'; binary=$2 ;;
      esac
      shift ;;
    --) args+=("$@"); break ;;
    *) args+=("$1") ;;
  esac
  shift
done
[[ -f $config ]] || fail '请用 --config 指定缓存配置文件'
if [[ -z $nix_bin ]]; then nix_bin=$(bash "$dir/native-nix.sh"); fi
[[ $nix_bin == /* && -f $nix_bin && -x $nix_bin ]] || fail '原生 Nix 必须是可执行文件的绝对路径'
[[ -f $release && -r $release ]] || fail '发行清单不可读'
tmp=$(mktemp -d "${TMPDIR:-/tmp}/nixcache.XXXXXXXXXXXX")
cleanup() {
  if [[ -f $tmp/nixcache ]]; then rm -- "$tmp/nixcache"; fi
  rmdir "$tmp"
}
trap cleanup EXIT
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
    # 仅将包装器提供的路径作为候选，仍需核对发行清单。
    installed=$(nix --nixcache-tool-path 2>/dev/null) || installed=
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

# flat 对应声明式 fetchurl 的固定输出，nar 保留执行位，可在 exec 前清理临时目录。
tool=$(run_client store add --mode nar --name "nixcache-$system" "$tmp/nixcache")
[[ $tool == /* && -x $tool && $(run_client hash file --type sha256 --sri "$tool") == "$hash" ]] || fail '无法取得已校验的可执行文件'
trap - EXIT
cleanup

# 只展开宿主的公开配置。值的业务约束由 Rust 入口解析。
settings=$(run_client eval --raw --file "$config" --apply '
  c: let fields = [ c.repo c.publicKey c.upstream (toString c.port) (toString c.temporaryPort) ];
  in assert builtins.all (x: builtins.match "[^\r\n]+" x != null) fields;
     builtins.concatStringsSep "\n" fields')
{
  IFS= read -r repo; IFS= read -r key; IFS= read -r upstream
  IFS= read -r service_port; IFS= read -r temporary_port
} <<< "$settings"
exec "$tool" exec-temporary --repo "$repo" --public-key "$key" --upstream "$upstream" \
  --service-port "$service_port" --temporary-port "$temporary_port" --native-nix "$nix_bin" "${args[@]}"
