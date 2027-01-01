# shellcheck shell=bash
# 复合步骤只把当前操作需要的输入映射到 shell。凭据不继承给普通子进程。
set -euo pipefail
umask 077
export -n CACHE_TOKEN ARTIFACT_KEY SIGNING_KEY
unset GITHUB_TOKEN GH_TOKEN

# 运行仓库与缓存目标可以不同。重跑时当前尝试号与回执来源分别传递。
run_context() {
  # shellcheck disable=SC2034 # 由各工作流步骤展开。
  context=(--repo "${CACHE_REPO:?}" --run-repository "${GITHUB_REPOSITORY:?}"
    --run-id "${GITHUB_RUN_ID:?}" --run-attempt "${GITHUB_RUN_ATTEMPT:?}")
}

# 每次调用独立提供只读描述符。后台代理可以在启动步骤退出后自行读取令牌。
registry_command() {
  nixcache "$@" --github-token-file /dev/fd/8 8<<<"${CACHE_TOKEN:?缺少 github-token}"
}

protected_command() {
  nixcache "$@" --artifact-key-file /dev/fd/7 7<<<"${ARTIFACT_KEY:?缺少 artifact-key}"
}

publication_command() {
  registry_command "$@" --artifact-key-file /dev/fd/7 7<<<"${ARTIFACT_KEY:?缺少 artifact-key}"
}

# gh 只接收本次步骤指定的作业令牌。
github() {
  GH_HOST=github.com GH_PROMPT_DISABLED=1 GH_TOKEN="${CACHE_TOKEN:?缺少 github-token}" gh "$@"
}

# 只传递参数和独立的密钥来源。原始退出与密文交付均由同一 Rust 命令负责。
diagnosed() {
  local stage=$1
  shift
  "$@" --sealed-diagnostic-output "$RUNNER_TEMP/$stage-diagnostic.enc" \
    --diagnostic-repo "${CACHE_REPO:?}" --diagnostic-key-file /dev/fd/9 9<<<"${ARTIFACT_KEY:?}"
}
