// 只读管理机脚本。用同一固定窗口的调用日志回查毫秒直方图，包含已完成清理的旧版本。
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { source } from '../actions/worker/config.mjs';
import { name } from './benchmark-cloud.mjs';
import { accountFor, cfEnvironment } from './benchmark-control.mjs';
import { counts, fetchEvents, histogramLimit } from './benchmark-metrics.mjs';

export function cpu(rows, totals) {
  const groups = new Map();
  assert.ok(rows.length && rows.length < histogramLimit);
  for (const { groups:[path, bucket], value, sampleInterval } of rows) {
    assert.equal(path.key, '$workers.event.path');
    assert.equal(bucket.key, '$workers.cpuTimeMs');
    assert.match(path.value, /^\/v1\/[a-z-]+$/);
    assert.ok(Number.isSafeInteger(bucket.value) && bucket.value >= 0);
    assert.ok(Number.isSafeInteger(value) && value > 0);
    assert.equal(sampleInterval, 1);
    if (!groups.has(path.value)) groups.set(path.value, []);
    groups.get(path.value).push({ ms:bucket.value, n:value });
  }
  assert.deepEqual([...groups.keys()].sort(), totals.map(row => row.groupKey).sort());
  const result = {};
  for (const { groupKey:path, value:count, sampleInterval } of totals) {
    assert.equal(sampleInterval, 1);
    const bins = groups.get(path).sort((a,b) => a.ms - b.ms);
    const sum = predicate => bins.reduce((total, {ms,n}) => total + (predicate(ms) ? n : 0), 0);
    assert.equal(sum(() => true), count);
    const percentile = p => {
      let rank = Math.ceil(p * count / 100);
      return bins.find(bin => (rank -= bin.n) <= 0).ms;
    };
    const aboveTen = sum(ms => ms > 10);
    result[path] = { count, p50:percentile(50), p99:percentile(99), max:bins.at(-1).ms,
      atTen:sum(ms => ms === 10), aboveTen, fraction:aboveTen / count };
  }
  return result;
}

function collect(root) {
  const read = file => JSON.parse(readFileSync(join(root, file)));
  // 直方图最多取 500 组，按每组预留 32 KiB 并向上取整到 16 MiB。溢出即拒绝该次结果。
  const histogramBuffer = 16 * 1024 * 1024;
  const cf = (...args) => JSON.parse(execFileSync(join(source, 'node_modules/.bin/cf'), args, {
    cwd:root, stdio:['ignore','pipe','pipe'], env:cfEnvironment(root), maxBuffer:histogramBuffer,
  }));
  assert.equal(statSync(root).mode & 0o077, 0);
  const auth = cf('auth','whoami','--json');
  assert.equal(accountFor(auth), read('created.json').account);
  const versions = read('versions.json');
  assert.equal(versions.length, 1);
  for (const ref of readdirSync(root).filter(file => /^\d+-\d+$/.test(file))) {
    const folder = join(root,ref);
    const raw = readdirSync(folder).filter(file => /^cloud-\d+\.json$/.test(file)).sort();
    if (!raw.length) continue;
    const { start,end,version,run,attempt,events,routes } = read(join(ref,raw.at(-1)));
    assert.equal(ref, run + '-' + attempt);
    assert.ok(version && version === versions[0].id);
    assert.ok(fetchEvents(events,version));
    const file = join(folder, 'cpu.json');
    const existing = existsSync(file) && read(join(ref,'cpu.json'));
    const filters = [{key:'$metadata.service',operation:'eq',type:'string',value:name},
      {key:'$workers.eventType',operation:'eq',type:'string',value:'fetch'}];
    const fields = [{value:'$workers.event.path',type:'string'}, {value:'$workers.cpuTimeMs',type:'number'}];
    const data = existing ? existing.data : cf('o11y','telemetry','query','--query-id','metadata-benchmark',
      '--view','calculations','--parameters-filters',JSON.stringify(filters),
      '--parameters-calculations','[{"operator":"count"}]','--parameters-group-bys',JSON.stringify(fields),
      '--parameters-limit',String(histogramLimit),'--timeframe-from',String(start),'--timeframe-to',String(end),
      '--limit',String(histogramLimit));
    const summary = cpu(counts(data), counts(routes));
    if (existing) {
      assert.deepEqual({start,end,version,summary}, {
        start:existing.start,end:existing.end,version:existing.version,summary:existing.summary,
      });
    } else {
      writeFileSync(file, JSON.stringify({at:Date.now(),start,end,version,summary,data}), {flag:'wx'});
    }
    console.log(ref, '已核对 CPU 分组', Object.keys(summary).length);
  }
}

if (import.meta.main) {
  process.umask(0o077);
  try {
    assert.ok(!process.env.GITHUB_ACTIONS && !process.env.CLOUDFLARE_API_TOKEN && !process.env.CLOUDFLARE_API_BASE_URL);
    collect(resolve(process.argv[2]));
  } catch (error) {
    console.error('复查 CPU 失败',error.name,error.status ?? '',
      error.stack?.split('\n').filter(line => line.includes('benchmark-cpu.mjs:')).join(' '));
    process.exitCode = 1;
  }
}
