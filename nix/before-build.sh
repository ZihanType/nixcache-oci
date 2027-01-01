# shellcheck shell=bash
# Nix daemon 在构建前必须核实本次调用仍然健康。
state=$("$1" --disable --noproxy '*' -fsS --max-time 3 --netrc-file "$2" "$3")
exec "$4" proxy-status <<<"$state"
