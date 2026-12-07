#!/usr/bin/env bash
set -euo pipefail

# 统一安装 nixcache 工具链 (nixcache-builder & nixcache-proxy)
# 仅直接下载并校验发行二进制，不提供源码安装入口，也不依赖 Nix。
# 若已存在则不重复安装 (支持通过 FORCE=true 强制覆盖安装)。

install_nixcache() {
    local force="${INPUT_FORCE:-${FORCE:-false}}"
    local version="${INPUT_VERSION:-${NIXCACHE_TOOL_VERSION:-}}"
    local tool_repository="${INPUT_REPOSITORY:-${GITHUB_ACTION_REPOSITORY:-ZihanType/nixcache-oci}}"
    local script_dir
    script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

    # 1. 检查已存在安装 (若未启用 force 且工具已在 PATH 中)
    if [[ "$force" != "true" ]]; then
        if command -v nixcache-builder &> /dev/null && command -v nixcache-proxy &> /dev/null; then
            local existing_builder
            existing_builder=$(command -v nixcache-builder)
            local existing_dir
            existing_dir=$(dirname "$existing_builder")
            echo ">>> nixcache tools (nixcache-builder & nixcache-proxy) are already installed at $existing_dir."
            echo ">>> Skipping installation. (Set force: true or FORCE=true to force reinstall)"
            if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
                echo "installed=false" >> "$GITHUB_OUTPUT"
                echo "bin-path=$existing_dir" >> "$GITHUB_OUTPUT"
            fi
            return 0
        fi
    fi

    local out_dir="${RUNNER_TEMP:-/tmp}/nixcache-bin-install"
    local bin_dir
    if ! command -v node &> /dev/null; then
        echo '::error::发行工具安装需要 Node.js 20+，请先准备 Node.js。'
        exit 1
    fi
    echo '>>> Install from verified release binaries (direct download)'
    bin_dir=$(node "$script_dir/install-binaries.mjs" "$tool_repository" "$version" "$out_dir")

    # 将完整安装的工具目录交给后续步骤。
    if [[ -n "${GITHUB_PATH:-}" ]]; then
        echo "$bin_dir" >> "$GITHUB_PATH"
    fi
    export PATH="$bin_dir:$PATH"

    if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
        echo "installed=true" >> "$GITHUB_OUTPUT"
        echo "bin-path=$bin_dir" >> "$GITHUB_OUTPUT"
    fi

    echo ">>> Successfully installed nixcache tools:"
    echo "    - nixcache-builder: $bin_dir/nixcache-builder"
    echo "    - nixcache-proxy:   $bin_dir/nixcache-proxy"
}

install_nixcache "$@"
