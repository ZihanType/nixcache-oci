#!/usr/bin/env bash
# 目标由两段式仓库名唯一确定。拒绝会让调用方误判写入或删除范围的环境配置。
set -euo pipefail

reject_settings() {
    local key
    for key in "$@"; do
        if [[ -n "${!key+x}" ]]; then
            echo "::error::当前操作不允许设置 $key。" >&2
            exit 1
        fi
    done
}

reject_settings NIXCACHE_REGISTRY NIXCACHE_REGISTRY_KIND
case "${GITHUB_ACTION_PATH##*/}" in
    finish) reject_settings NIXCACHE_TARGET_TAG ;;
    gc) reject_settings NIXCACHE_GC_POLICY NIXCACHE_DELETE_BLOBS NIXCACHE_STRICT NIXCACHE_PURGE_ALL NIXCACHE_FILTER_ALL ;;
esac

if [[ ! "$CACHE_REPO" =~ ^[a-zA-Z0-9-]+/[a-zA-Z0-9._-]+$ || "${CACHE_REPO#*/}" == . || "${CACHE_REPO#*/}" == .. ]]; then
    echo '::error::repo 仅接受 owner/repo，工具会自动追加 /nix-cache。' >&2
    exit 1
fi
