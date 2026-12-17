#!/usr/bin/env bash
# 三个发行目标共用同一套工具。cargo-zigbuild 优先查找 Python 的 ziglang。
set -euo pipefail

python3 -m pip install cargo-zigbuild==0.25.0 ziglang==0.17.1
cargo-zigbuild --version
python3 -m ziglang version
