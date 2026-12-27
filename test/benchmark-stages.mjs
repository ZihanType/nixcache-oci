import assert from 'node:assert/strict';

export function stages(t) {
  const result = {};
  let start = t.start;
  for (const [phase,end] of Object.entries({
    targets:t.registered, startup:t.ready, nix:t.built, finish:t.written, handoff:t.transfer,
    transfer:t.received, renew:t.renewed, snapshot:t.frozen, verify:t.verified,
  })) {
    assert.ok(Number.isSafeInteger(start) && Number.isSafeInteger(end) && start <= end);
    result[phase] = end - start;
    start = end;
  }
  return { ...result, freeze:t.frozen - t.received, total:t.verified - t.start };
}

// 只统计本机客户端记录的完整往返。缺少请求明细时不能以服务端 CPU 或墙钟时间替代。
export function latency(rows, start, end) {
  const ms = rows.filter(row => row.kind === 'worker' && row.at >= start && row.at < end)
    .map(row => row.ms).sort((a,b) => a - b);
  if (!ms.length || ms.some(value => !Number.isFinite(value) || value < 0)) return null;
  const p = rank => ms[Math.ceil(rank * ms.length / 100) - 1];
  return { p50:p(50), p99:p(99), max:ms.at(-1), sum:ms.reduce((n,value) => n + value, 0) };
}
