# shellcheck shell=bash
# 两种代理都在构建前检查同一份状态，参数依次是 curl、认证文件和查询地址。
state=$("$1" --disable --noproxy '*' -fsS --max-time 3 --netrc-file "$2" "$3")
[[ "$state" == *'"integrity_error":true'* ]] && { echo '缓存内容校验失败，停止本地构建' >&2; exit 1; }
[[ "$state" == *'"remote_connected":true'* ]] || { echo '缓存读取中断，停止本地构建' >&2; exit 1; }
