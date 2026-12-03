#!/usr/bin/env bash
# 模拟 Nix 安装，验证标签清单和显式输入的优先级，不下载或构建工具。
set -euo pipefail
project_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
temporary=$(mktemp -d)
trap 'rm -rf "$temporary"' EXIT
mkdir -p "$temporary/bin" "$temporary/workspace"
cat > "$temporary/bin/nix" <<'NIX'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$@" > "$INSTALL_TEST_ARGUMENTS"
while (( $# )); do
    if [[ "$1" == --out-link ]]; then
        mkdir -p "$2/bin"
        exit 0
    fi
    shift
done
exit 1
NIX
chmod +x "$temporary/bin/nix"
export PATH="$temporary/bin:$PATH"
export RUNNER_TEMP="$temporary/run"
export INSTALL_TEST_ARGUMENTS="$temporary/arguments"
export GITHUB_WORKSPACE="$temporary/workspace"
printf 'obsolete-version\n' > "$GITHUB_WORKSPACE/.nixcache-version"
export VERSION=unrelated-environment-version
export INPUT_FORCE=true
export INPUT_SOURCE=binary
export INPUT_REPOSITORY=ZihanType/nixcache-oci
export NIXCACHE_TOOL_VERSION=''
export INPUT_VERSION=''
bash "$project_dir/install/install.sh"
grep -Fx -- "path:$project_dir#cache-builder-bin" "$INSTALL_TEST_ARGUMENTS"
export NIXCACHE_TOOL_VERSION=environment-version
export INPUT_VERSION=v1.0.0
export SOURCE=source
bash "$project_dir/install/install.sh"
grep -Fx -- 'github:ZihanType/nixcache-oci/v1.0.0#cache-builder-bin' "$INSTALL_TEST_ARGUMENTS"
export INPUT_SOURCE=source
bash "$project_dir/install/install.sh"
grep -Fx -- 'github:ZihanType/nixcache-oci/v1.0.0#cache-builder' "$INSTALL_TEST_ARGUMENTS"
