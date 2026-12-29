#!/usr/bin/env bash
# 配置检查只接收公开参数和秘密输入是否已给出的判断结果。
set -euo pipefail

if [[ "$INPUTS_PRESENT" != true ]]; then
    echo '::error::请检查本次操作所需的 Action 输入是否齐全。' >&2
    exit 1
fi
if [[ -n "$CACHE_REPO" ]] && { [[ ! "$CACHE_REPO" =~ ^[a-zA-Z0-9-]+/[a-zA-Z0-9._-]+$ ]] ||
    [[ "${CACHE_REPO#*/}" == . || "${CACHE_REPO#*/}" == .. ]]; }; then
    echo '::error::repo 仅接受 owner/repo，工具会自动追加 /nix-cache。' >&2
    exit 1
fi
for flag in "$@"; do
    if [[ "$flag" != 'true' && "$flag" != 'false' ]]; then
        echo '::error::布尔输入仅接受 true 或 false。' >&2
        exit 1
    fi
done
