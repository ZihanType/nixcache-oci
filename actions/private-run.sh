#!/usr/bin/env bash
# 原始输出可能含私有提交、构建路径或服务端错误。只允许经过校验的进度进入公开日志。
set -euo pipefail
umask 077
stage=$1
shift
: "${RUNNER_TEMP:?}"
nixcache artifact check-key
log=$(mktemp "$RUNNER_TEMP/nixcache-private.XXXXXX")
trap 'rm -f "$log"' EXIT
status=0
env -u NIXCACHE_ARTIFACT_KEY -u GITHUB_STEP_SUMMARY "$@" >"$log" 2>&1 || status=$?
# 完整匹配 Rust Progress 的固定字段。不能按关键词排除字符串后透传原始日志。
LC_ALL=C grep -aE '^\[(捕获|发布|回收)进度\] (计算捕获闭包|核对官方缓存|上传缺失归档|校验并准备 NAR 受控清单|读取索引和账本|读取全局生产索引|读取全局分片|写入变更分片|读取上传时间账本|写入上传时间账本|提交全局索引和账本|确认过期历史快照|删除历史快照|扫描未登记的孤立 NAR|检查包版本删除权限|删除 NAR 版本并确认结果)：[0-9]+/[0-9]+（([0-9.]+%|无待处理项)），(完成|失败)，已用时 [0-9.]+ 秒 \| 缓存命中 [0-9]+，未命中 [0-9]+（无效 [0-9]+），写入 [0-9]+，写入失败 [0-9]+ \| 调用 GET [0-9]+ / HEAD [0-9]+ / 写入 [0-9]+ / DELETE [0-9]+ \| 重试 [0-9]+ 次，退避 [0-9.]+ 秒，其他显式等待 [0-9.]+ 秒$' "$log" || true
if (( status )); then
  printf '::error::%s 阶段失败，请查看加密诊断。\n' "$stage"
  nixcache artifact seal diagnostic "$log" "$RUNNER_TEMP/$stage-diagnostic.enc"
fi
exit "$status"
