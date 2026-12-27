import assert from 'node:assert/strict';
import test from 'node:test';
import { observation } from './benchmark-metrics.mjs';

test('按 UTC 拆分 ABR 字节参考值，保留账户其他服务和未署名数据，不推算账单', () => {
  const start = Date.parse('2026-12-01T23:59:00Z');
  const end = Date.parse('2026-12-04T00:00:00Z');
  const bin = '2026-12-01 00:00:00';
  const service = 'nixcache-metadata-benchmark';
  const source = { events: 12, breakdown: [
    { bin, dataset: 'otel', service, count: 1, eventSize: 50 },
    { bin, dataset: 'cloudflare-workers', service, count: 3, eventSize: 145 },
    { bin, dataset: 'otel', service: '', count: 5, eventSize: 99 },
    { bin: '2026-12-02 00:00:00', dataset: 'otel', service: 'another', count: 3, eventSize: 172 },
  ] };
  assert.deepEqual(observation(source, start, end), [
    { day: '2026-12-01', fullDay: false, accountAbrBytes: 294, projectAbrBytes: 195 },
    { day: '2026-12-02', fullDay: true, accountAbrBytes: 172, projectAbrBytes: null },
    { day: '2026-12-03', fullDay: true, accountAbrBytes: null, projectAbrBytes: null },
  ]);
});

test('事件合计不符、字节缺失或分桶越界时拒绝参考读数', () => {
  const start = Date.parse('2026-12-01T00:00:00Z');
  const end = start + 60_000;
  const row = { bin: '2026-12-01 00:00:00', dataset: 'otel', service: '', count: 2, eventSize: 140 };
  for (const bad of [{ count: 3 }, { eventSize: undefined }, { eventSize: -1 }, { bin: '2026-12-02 00:00:00' }]) {
    assert.throws(() => observation({ events: 2, breakdown: [{ ...row, ...bad }] }, start, end));
  }
});

test('拒绝既有数据库、同名脚本和错误控制面返回', async () => {
  const { requireVacant } = await import('./benchmark-cloud.mjs');
  requireVacant([], []);
  for (const result of [[{}, []], [[], [{}]], [[{}], []], [null, []]]) {
    assert.throws(() => requireVacant(...result));
  }
});

test('云端样本只允许独立 Linux 分支、真实运行与尝试，拒绝其他 Worker', async () => {
  const { jobIdentity } = await import('./benchmark-cloud.mjs');
  const ref = 'refs/heads/bench/metadata-18-20261227';
  const job = { RUNNER_OS:'Linux', GITHUB_EVENT_NAME:'push', GITHUB_RUN_ID:'429', GITHUB_RUN_ATTEMPT:'3',
    GITHUB_REPOSITORY:'ZihanType/nixcache-oci', GITHUB_REF:ref,
    GITHUB_WORKFLOW_REF:'ZihanType/nixcache-oci/.github/workflows/metadata-benchmark.yml@' + ref };
  const url = 'https://nixcache-metadata-benchmark.example.workers.dev';
  assert.deepEqual(jobIdentity(job, url), { run:'429', attempt:'3', ref, repo:'ZihanType/nixcache-oci' });
  for (const bad of [{ GITHUB_RUN_ID:'' }, { GITHUB_RUN_ATTEMPT:'0' }, { RUNNER_OS:'macOS' },
    { GITHUB_REF:'refs/heads/main' }, { GITHUB_WORKFLOW_REF:'other' }, { GITHUB_EVENT_NAME:'pull_request' }]) {
    assert.throws(() => jobIdentity({ ...job, ...bad }, url));
  }
  assert.throws(() => jobIdentity(job, url.replace('-benchmark','')));
});

test('暖轮只恢复同一密钥和来源下未改动的回环归档', async () => {
  const { seal, open } = await import('./benchmark-cloud.mjs');
  const key = Buffer.alloc(32, 1);
  const record = { archive:'private-input', run:'429', attempt:'1' };
  const encrypted = seal(record, key, 'baseline');
  assert.ok(!encrypted.includes('private-input'));
  assert.deepEqual(open(encrypted, key, 'baseline'), record);
  assert.throws(() => open(encrypted, key, 'candidate'));
  assert.throws(() => open(encrypted, Buffer.alloc(32, 2), 'baseline'));
  encrypted[encrypted.length - 1] ^= 1;
  assert.throws(() => open(encrypted, key, 'baseline'));
});

test('同窗项目和账户分别读取 CPU 分位及 SQL，采样和缺项不可视为精确', async () => {
  const { metrics } = await import('./benchmark-metrics.mjs');
  const workers = [{ sum:{ requests:7 }, avg:{ sampleInterval:1 }, quantiles:{ cpuTimeP50:250, cpuTimeP99:4800 } }];
  const d1 = [{ avg:{ sampleInterval:1 }, sum:{ readQueries:30, writeQueries:9, rowsRead:100, rowsWritten:21 } }];
  assert.deepEqual(metrics(workers, d1), { requests:7, cpuP50Ms:0.25, cpuP99Ms:4.8, queries:39,
    rowsRead:100, rowsWritten:21, unsampled:true });
  assert.equal(metrics([], d1).requests, null);
  assert.equal(metrics(workers, []).queries, null);
  assert.equal(metrics(workers, []).unsampled, false);
  d1[0].avg.sampleInterval = 4;
  assert.equal(metrics(workers, d1).unsampled, false);
});

test('按端点核对客户端实测，多次请求分别计入，漏报一项不补零', async () => {
  const { costs } = await import('./benchmark-metrics.mjs');
  const row = { kind:'worker', route:'/v1/renew', at:2000, status:200, retry:false, d1:{ queries:7, read:108, written:14 } };
  const result = costs([row, {...row, retry:true, d1:null}, {kind:'manifest', at:2000}], 2000, 4000);
  assert.equal(result.requests, 2);
  assert.equal(result.retries, 1);
  assert.equal(result.rowsWritten, null);
  assert.deepEqual(costs([row], 2000, 4000), {requests:1, queries:7, rowsRead:108, rowsWritten:14, retries:0});
  assert.equal(costs([], 2000, 4000), null);
});

test('不同真实运行的探针独立，业务条目仍逐一核对路径、归档、引用与签名', async () => {
  const { business } = await import('./benchmark-cloud.mjs');
  const probe = '0'.repeat(32);
  const input = { manifest_digest:'control', entry:{ nar_digest:'body', nar_size:13, narinfo_meta:{
    store_path:'input', nar_hash:'nar', references:['dep'], signatures:['sig'], file_size:22 } } };
  const capture = { probe:'/nix/store/' + probe + '-probe', private:{ [probe]:{}, input } };
  const other = structuredClone(capture);
  other.private[probe] = { entry:{} };
  assert.equal(business(capture), business(other));
  other.private.input.entry.narinfo_meta.signatures = ['another'];
  assert.notEqual(business(capture), business(other));
});

test('固定窗口复查与首报隔离，跨窗口、服务换版和相同采集时间拒绝配对', async () => {
  const { pair } = await import('./benchmark-metrics.mjs');
  const first = { start:1000, end:3000, at:4000, version:'a', run:'111', attempt:'1', label:'baseline' };
  const last = { ...first, at:10000 };
  pair(first, last);
  for (const bad of [{ start:2000 }, { at:4000 }, { run:'112' }, { attempt:'2' }, { version:'b' }]) {
    assert.throws(() => pair(first, { ...last, ...bad }));
  }
});

test('以事前同规模计划为分母，缺值和零分母不能产生有限相对误差', async () => {
  const { compare } = await import('./benchmark-metrics.mjs');
  const actual = { requests:12, queries:0, rowsRead:30, rowsWritten:null };
  const estimate = { requests:10, queries:0, rowsRead:40, rowsWritten:1 };
  assert.deepEqual(compare(estimate, actual), {
    requests:{ absolute:2, relative:0.2 }, queries:{ absolute:0, relative:null },
    rowsRead:{ absolute:10, relative:0.25 }, rowsWritten:{ absolute:null, relative:null },
  });
});

test('模板只向临时分支请求单个 Linux 作业，不授予生产和包写入权限', async () => {
  const { workflow } = await import('./benchmark-cloud.mjs');
  const tag = '20261228';
  const sample = workflow(tag, 'candidate', '2500', '1', '400', '399', 'a'.repeat(64));
  for (const yaml of [sample, workflow(tag,'compile'), workflow(tag,'tuning')]) {
    assert.match(yaml, /branches: \[bench\/metadata-18-20261228\]/);
    assert.equal(yaml.match(/runs-on:/g).length, 1);
    assert.match(yaml, /runs-on: ubuntu-/);
    assert.doesNotMatch(yaml, /macos|packages:|CLOUDFLARE|environment:|workflow_dispatch|NIXCACHE_SIGNING/);
  }
  assert.match(sample, /id-token: write/);
  assert.match(sample, /secrets.NCW_BENCHMARK_18_20261228/);
  assert.match(sample, /clients\/candidate candidate 2500 1 400/);
  const narrow = workflow(tag, 'narrow', '2500', '0', '402', '399', 'b'.repeat(64));
  assert.match(narrow, /clients\/narrow candidate 2500 0 402/);
  assert.match(workflow(tag, 'tuning'), /out\/narrow/);
  assert.throws(() => workflow('main', 'compile'));
  assert.throws(() => workflow(tag, 'candidate', '2500', '1', '400', '399', 'not-a-digest'));
});

test('冻结快照按原始字节保存，非 UTF-8 密文可由独立接收方逐字节恢复', async () => {
  const { open, seal, snapshotEvidence } = await import('./benchmark-cloud.mjs');
  const key = Buffer.alloc(32, 8);
  const bytes = Buffer.from([0, 0xff, 0xfe, 0x42, 0x81, 0xc0, 0xf0, 0x9f]);
  const saved = seal(snapshotEvidence(bytes), key, 'baseline');
  const verified = open(saved, key, 'baseline');
  assert.deepEqual(Buffer.from(verified.snapshotBase64, 'base64'), bytes);
});

test('累积回环材料只沿用同版实际成功尝试，拒绝错轮或错尝试', async () => {
  const { resume } = await import('./benchmark-cloud.mjs');
  const sample = { seed:false, paths:2500, run:'72', attempt:'2', verify:{ complete:true, level:'light' } };
  const prior = { 'sample.json':JSON.stringify(sample), 'registry.json':'registry', baseReceipt:'base',
    identity:{run:'72',attempt:'2'}, originRun:'71', originAttempt:'1' };
  assert.deepEqual(resume(prior, '72','2',2500), {
    registry:'registry', baseReceipt:'base', originRun:'71', originAttempt:'1',
  });
  assert.throws(() => resume(prior, '72','1',2500));
  assert.throws(() => resume(prior, '73','2',2500));
  assert.throws(() => resume({...prior, diagnostic:'failed'}, '72','2',2500));
});

test('关键计量不齐必须待查，抽样与客户计量不符均只供参考', async () => {
  const { quality } = await import('./benchmark-metrics.mjs');
  const project = { requests:17, queries:45, rowsRead:92, rowsWritten:20, cpuP50Ms:1, cpuP99Ms:3, unsampled:true };
  const item = { project, traces:2, workerEvents:5, invocationCount:17, intervals:[1], measured:project, traceErrors:0 };
  assert.equal(quality(item), 'complete');
  assert.equal(quality({ ...item, project:{...project,queries:null} }), 'pending');
  assert.equal(quality({ ...item, traces:0 }), 'pending');
  assert.equal(quality({ ...item, project:{...project,unsampled:false} }), 'reference');
  assert.equal(quality({ ...item, invocationCount:16 }), 'reference');
  assert.equal(quality({ ...item, measured:{...project,rowsRead:91} }), 'reference');
});

test('上一轮与本轮全部受控归档、清单及探针必须仍可读取', async () => {
  const { checkRegistry } = await import('./benchmark-cloud.mjs');
  const tag = 'nixcache-nar-123';
  const entry = { entry:{ nar_digest:'sha256:123' }, manifest_digest:'control' };
  const registry = { tags:{ [tag]:'control' }, blobs:{ 'sha256:123':'body' }, manifests:{ control:'manifest' } };
  assert.equal(checkRegistry(registry,[entry]), 1);
  assert.throws(() => checkRegistry({ ...registry, manifests:{} },[entry]));
  assert.throws(() => checkRegistry({ ...registry, blobs:{} },[entry]));
  assert.throws(() => checkRegistry({ ...registry, tags:{ [tag]:'other' } },[entry]));
});

test('按路由和毫秒分组复算调用 CPU，10 ms 临界值单列，分组与总量不符时不可下结论', async () => {
  const { cpu } = await import('./benchmark-cpu.mjs');
  const path = '/v1/reuse';
  const group = (value, ms) => ({ value, sampleInterval:1, groups:[
    { key:'$workers.event.path', value:path }, { key:'$workers.cpuTimeMs', value:ms },
  ] });
  const rows = [group(1,43), group(2,12), group(4,6), group(1,10)];
  const total = [{ groupKey:path, value:8, sampleInterval:1 }];
  assert.deepEqual(cpu(rows, total), { [path]:{
    count:8, p50:6, p99:43, max:43, atTen:1, aboveTen:3, fraction:0.375,
  } });
  assert.throws(() => cpu(rows.slice(1), total));
  assert.throws(() => cpu([...rows,group(1,null)], total));
  assert.throws(() => cpu(rows, [{...total[0], sampleInterval:5}]));
  rows[1].sampleInterval = 2;
  assert.throws(() => cpu(rows, total));
});

test('收尾、回执传输、续期、冻结和验收沿用固定时间边界，核对阶段合计', async () => {
  const { stages } = await import('./benchmark-stages.mjs');
  const times = { start:5, registered:11, ready:15, built:18, written:20, transfer:22,
    received:25, renewed:26, frozen:29, verified:35 };
  assert.deepEqual(stages(times), { targets:6, startup:4, nix:3, finish:2, handoff:2, transfer:3,
    renew:1, snapshot:3, verify:6, freeze:4, total:30 });
  assert.throws(() => stages({ ...times, received:27 }));
});

test('按请求实测往返分位数，计入重试，累计等待不能替代并行作业总耗时', async () => {
  const { latency } = await import('./benchmark-stages.mjs');
  const one = { kind:'worker', at:18, ms:9 };
  const rows = [{ ...one,at:15,ms:44 }, one, {...one,at:19,ms:34,retry:true},
    {...one,kind:'download'}, {...one,at:20,ms:999}];
  assert.deepEqual(latency(rows,15,20), { p50:34, p99:44, max:44, sum:87 });
  assert.equal(latency([],0,1), null);
});

test('统计窗口向外对齐整秒，结束时间已在整秒时不追加一秒', async () => {
  const { windowFor } = await import('./benchmark-metrics.mjs');
  assert.deepEqual(windowFor(1999,2000),{start:1000,end:2000});
  assert.deepEqual(windowFor(1999,2001),{start:1000,end:3000});
});

test('名称筛选为空时只沿用已核实的唯一版本计量，不能以账户或其他版本补齐', async () => {
  const { projectMetrics } = await import('./benchmark-metrics.mjs');
  const byVersion = { dimensions:{scriptVersion:'v1'}, sum:{requests:31}, avg:{sampleInterval:1},
    quantiles:{cpuTimeP50:1600,cpuTimeP99:4800} };
  const raw = { workers:[], versionWorkers:[byVersion], allWorkers:[{sum:{requests:900}}],
    database:[{avg:{sampleInterval:1},sum:{readQueries:7,writeQueries:1,rowsRead:8,rowsWritten:2}}] };
  const fallback = projectMetrics(raw,'v1');
  assert.equal(fallback.workerSource,'scriptVersion');
  assert.equal(fallback.project.requests,31);
  assert.equal(fallback.project.cpuP99Ms,4.8);
  assert.equal(fallback.project.rowsWritten,2);
  assert.equal(fallback.workersInterval,1);
  assert.equal(projectMetrics(raw,'v2').project.requests,null);
  assert.equal(projectMetrics({...raw,versionWorkers:[byVersion,byVersion]},'v1').project.requests,null);
  assert.equal(projectMetrics({...raw,workers:null},'v1').project.requests,null);
  assert.equal(projectMetrics({...raw,workers:[byVersion]},'v1').workerSource,'scriptName');
});

test('管理端只接受唯一已登录账户和已记录的唯一 Worker 版本', async () => {
  const { accountFor, versionFor } = await import('./benchmark-control.mjs');
  const id = 'a'.repeat(32);
  const auth = { authenticated:true, tokenValid:true, accounts:[{id}] };
  const deployed = [{id:'verified'}];
  assert.equal(accountFor(auth),id);
  assert.equal(versionFor([{id:'verified'}],deployed),'verified');
  for (const result of [{tokenValid:false},{accounts:[]},{accounts:[{id},{id}]}]) {
    assert.throws(() => accountFor({...auth,...result}));
  }
  for (const result of [[],[{}],[{id:'other'}],[...deployed,...deployed]]) {
    assert.throws(() => versionFor(result,deployed));
    assert.throws(() => versionFor(deployed,result));
  }
});
