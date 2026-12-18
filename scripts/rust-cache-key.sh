#!/usr/bin/env bash
# stable 会随发行更新。精确命中和回退查找都只复用同一 rustc 版本的编译产物。
set -euo pipefail
version=$(rustc --version)
read -r compiler release _ <<< "$version"
[[ "$compiler" == rustc && -n "$release" ]]
printf 'prefix=%s-%s-%s-rustc-%s-\n' "$RUNNER_OS" "$RUNNER_ARCH" "${1:?缺少构建任务名}" "$release" >> "$GITHUB_OUTPUT"
