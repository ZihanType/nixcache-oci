#!/usr/bin/env bash
# 复合 Action 对未知输入只会给出警告。显式识别旧输入，在安装工具前中止。
set -euo pipefail

reject_setting() {
    echo "::error::$1 已移除，请删除该配置后重试。" >&2
    exit 1
}

[[ "$REMOVED_REGISTRY" == __unset__ ]] || reject_setting registry
[[ "$REMOVED_REGISTRY_KIND" == __unset__ ]] || reject_setting registry-kind
[[ -z "${NIXCACHE_REGISTRY+x}" ]] || reject_setting NIXCACHE_REGISTRY
[[ -z "${NIXCACHE_REGISTRY_KIND+x}" ]] || reject_setting NIXCACHE_REGISTRY_KIND

if [[ -n "${REMOVED_TARGET_TAG+x}" ]]; then
    [[ "$REMOVED_TARGET_TAG" == __unset__ ]] || reject_setting target-tag
    [[ -z "${NIXCACHE_TARGET_TAG+x}" ]] || reject_setting NIXCACHE_TARGET_TAG
fi

if [[ -n "${REMOVED_DELETE_BLOBS+x}" ]]; then
    [[ "$REMOVED_POLICY" == __unset__ ]] || reject_setting policy
    [[ -z "${NIXCACHE_GC_POLICY+x}" ]] || reject_setting NIXCACHE_GC_POLICY
    [[ "$REMOVED_DELETE_BLOBS" == __unset__ ]] || reject_setting delete-blobs
    [[ "$REMOVED_STRICT" == __unset__ ]] || reject_setting strict
    [[ -z "${NIXCACHE_DELETE_BLOBS+x}" ]] || reject_setting NIXCACHE_DELETE_BLOBS
    [[ -z "${NIXCACHE_STRICT+x}" ]] || reject_setting NIXCACHE_STRICT
fi

if [[ ! "$CACHE_REPO" =~ ^[a-zA-Z0-9-]+/[a-zA-Z0-9._-]+$ || "${CACHE_REPO#*/}" == . || "${CACHE_REPO#*/}" == .. ]]; then
    echo '::error::repo 仅接受 owner/repo，工具会自动追加 /nix-cache。' >&2
    exit 1
fi
