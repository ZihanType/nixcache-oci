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

# 附带诊断始终先写临时密文。加密程序中途退出时不交付半成品或明文。
seal_diagnostic() {
  local input=$1 output=$2 sealed
  [[ -f "$input" && ! -L "$input" && -s "$input" ]] || return 0
  sealed="$input.enc"
  if ! protected_command artifact seal diagnostic "$input" "$sealed" "${context[@]}" >/dev/null 2>&1 ||
     ! mv "$sealed" "$output" 2>/dev/null; then
    rm -f "$sealed"
    echo '::warning::无法加密附带诊断。' >&2
  fi
  return 0
}

# 保留原命令的标准输出和退出码，尤其是快照验证的 JSON 及其独立的修复依据。
diagnosed() (
  local stage=$1 directory status=0
  shift
  if ! directory=$(mktemp -d "$RUNNER_TEMP/nixcache-diagnostic.XXXXXX" 2>/dev/null); then
    echo '::warning::无法创建附带诊断目录。' >&2
    "$@"
    exit $?
  fi
  trap 'rm -rf "$directory"' EXIT
  "$@" --diagnostic-output "$directory/trace" || status=$?
  seal_diagnostic "$directory/trace" "$RUNNER_TEMP/$stage-diagnostic.enc"
  exit "$status"
)
