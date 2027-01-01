# shellcheck shell=bash
# 只接受调用方已校验的构建轮次，从当前运行下载原件并核对冻结记录。
diagnosed download registry_command snapshot download --round "$ROUND" --output-directory "$RUNNER_TEMP" "$@"
diagnosed restore protected_command snapshot restore --input snapshot.enc --round "$ROUND" "$@"
