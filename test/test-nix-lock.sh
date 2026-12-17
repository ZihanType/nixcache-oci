#!/usr/bin/env bash
# 两个 Flake 必须能直接使用已提交的锁，传统入口不能依赖 Flakes 或本机频道。
set -euo pipefail
cd "$(dirname "$0")/.."
export NIX_PATH=

nix flake check --no-build --no-update-lock-file --all-systems .
nix flake check --no-build --no-update-lock-file --all-systems path:./examples/flake

for package in cache-proxy cache-builder cache-proxy-bin cache-builder-bin; do
    legacy=$(nix-instantiate --option experimental-features '' default.nix -A "$package")
    flake=$(nix eval --raw --no-update-lock-file ".#$package.drvPath")
    if [[ "$legacy" != "$flake" ]]; then
        printf '%s 的两种入口生成了不同的构建计划\n%s\n%s\n' "$package" "$legacy" "$flake" >&2
        exit 1
    fi
done

nix-instantiate --option experimental-features '' examples/legacy/default.nix -A nixcache-test
