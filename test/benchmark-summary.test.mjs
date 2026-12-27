// 只构造管理端汇总需要的合成附件和同窗读数，不调用云端或使用工作流凭据。
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { name, seal, snapshotEvidence } from './benchmark-cloud.mjs';

function example(t) {
  const root = mkdtempSync(join(tmpdir(), 'summary-'));
  t.after(() => rmSync(root, {recursive:true, force:true}));
  const key = Buffer.alloc(32, 1);
  const save = (path,data) => writeFileSync(join(root,path),JSON.stringify(data));
  const folder = 'candidate/10-1';
  mkdirSync(join(root,folder), {recursive:true});
  writeFileSync(join(root,'cipher'),key.toString('base64'));
  save('plan.json', {});
  save('candidate/versions.json',[{id:'version'}]);
  const job = { databaseId:10, attempt:1, headBranch:'bench/metadata-18-20261227', event:'push',
    status:'completed', conclusion:'success' };
  save(folder + '/job.json',job);
  const identity = { run:'10', attempt:'1', ref:'refs/heads/' + job.headBranch };
  const sample = { ...identity, seed:true, change:0, uploaded:2, paths:1, system:'x86_64-linux', input:'input',
    times:{ start:1800, registered:1810, ready:1820, built:1830, written:1850, transfer:1860,
      received:1870, renewed:1880, frozen:1890, verified:2050 },
    verify:{ level:'light', complete:true, round:1, attempts:{ 'x86_64-linux':1 } } };
  const probe = '0'.repeat(32);
  const item = id => ({ entry:{ nar_digest:'sha256:' + id, nar_size:7, narinfo_meta:{ store_path:id,
    references:[], signatures:['sig'], file_size:7, nar_hash:id } }, manifest_digest:'control-' + id });
  const capture = { probe:'/nix/store/' + probe + '-probe', private:{ [probe]:item('a'), business:item('b') } };
  const registry = { tags:{}, blobs:{}, manifests:{} };
  const archive = [];
  for (const id of ['a','b']) {
    registry.tags['nixcache-nar-' + id] = 'control-' + id;
    registry.blobs['sha256:' + id] = 'blob';
    registry.manifests['control-' + id] = 'manifest';
    archive.push({ start:1900, status:200, op:'HEAD', path:'/blobs/sha256:' + id },
      { start:1900, status:200, op:'GET', path:'/manifests/nixcache-nar-' + id });
  }
  const call = { kind:'worker', route:'/v1/reuse', at:1900, ms:5, d1:{ queries:2, read:3, written:1 } };
  const record = { identity, seed:'-', ...snapshotEvidence(Buffer.from('nixcache-artifact-v1')),
    'sample.json':JSON.stringify(sample), 'receipt.json':JSON.stringify({capture}),
    'registry.json':JSON.stringify(registry), 'archive.json':JSON.stringify(archive),
    operations:JSON.stringify(call) };
  const project = { requests:1, cpuP50Ms:1, cpuP99Ms:2, queries:2, rowsRead:3, rowsWritten:1, unsampled:true };
  const cloud = { ...identity, label:'candidate', version:'version', start:1000, end:3000,
    project, graphql:{ workers:[], database:[] }, traces:{ traces:[{services:[name]}] },
    events:{ events:{ events:[{ $workers:{ eventType:'fetch', scriptVersion:{id:'version'} } }] } },
    routes:{ calculations:[{ operator:'count', aggregates:[{groupKey:call.route, value:1, sampleInterval:1}] }] } };
  function summarize(success = true, report = true) {
    writeFileSync(join(root,folder,'report.bin'),seal(record,key,'candidate'));
    for (const at of [4000,5000]) save(folder + '/cloud-' + at + '.json',{ ...cloud, at });
    const result = spawnSync(process.execPath, ['test/benchmark-summary.mjs',root,'candidate'], {encoding:'utf8'});
    assert.equal(result.status, success ? 0 : 1,result.stderr);
    if (report) return JSON.parse(readFileSync(join(root,'summary-candidate.json')));
  }
  return { summarize, call, record, cloud, root, save, job };
}

test('整秒窗口与实际耗时分开，未归因差额保留方向、边界和缺失值', t => {
  const { summarize, record, call, cloud } = example(t);
  record.operations = [999, 1000, 1900, 2999, 3000].map(at => JSON.stringify({...call,at})).join('\n');
  Object.assign(cloud.project, { queries:8, rowsWritten:null });
  const {summary:[row]} = summarize(false);
  assert.equal(row.timing.total,250);
  assert.equal(row.measured.requests,3);
  assert.equal(row.routes[call.route].client.requests,3);
  assert.deepEqual(row.discrepancy,{ requests:-2, queries:2, rowsRead:-6, rowsWritten:null });
  assert.equal(row.quality,'pending');
});

test('日志分组乱序时按含义对账，保留只在客户端或只在云端出现的路由', t => {
  const { summarize, call, cloud } = example(t);
  const other = '/v1/renew';
  cloud.routes.calculations[0].aggregates[0].groupKey = other;
  cloud.routes.calculations.unshift({ alias:'cpu_max', aggregates:[{groupKey:other,value:8,sampleInterval:1}] });
  const {summary:[row]} = summarize();
  assert.equal(row.routes[other].count,1);
  assert.equal(row.routes[other].cpu_max,8);
  assert.equal(row.routes[other].client,null);
  assert.equal(row.routes[call.route].count,null);
  assert.equal(row.routes[call.route].client.requests,1);
  assert.equal(row.quality,'reference');
});

test('未返回项目读数、调用或追踪时保留未知，同窗复查不能把样本判为完整', t => {
  const { summarize, cloud } = example(t);
  for (const field of ['traces','routes','events','project','graphql']) delete cloud[field];
  const {summary:[row],pending} = summarize(false);
  assert.deepEqual(pending,['10-1']);
  assert.equal(row.quality,'pending');
  assert.equal(row.discrepancy.requests,null);
  assert.equal(row.project,null);
  assert.equal(row.traces,null);
  assert.equal(row.invocationCount,null);
});

test('无附件的失败尝试单列，失败后起点未经复核时后续成功样本待查', t => {
  const { root, save, job, summarize } = example(t);
  mkdirSync(join(root,'candidate/9-2'));
  save('candidate/9-2/job.json',{...job, databaseId:9, attempt:2, conclusion:'failure',
    updatedAt:'1970-01-01T00:00:00Z'});
  const {failures,pending} = summarize(false);
  assert.deepEqual(failures.map(row => row.ref),['9-2']);
  assert.deepEqual(pending,['10-1']);
  save('candidate/before--.json',{at:500,paths:0});
  assert.equal(summarize().summary[0].quality,'complete');
});

test('前序运行存在时不能把暖轮当作空库种子，即使最终回执验收成功', t => {
  const { record,summarize } = example(t);
  record.seed = '9';
  record.seedAttempt = '2';
  summarize(false, false);
});

test('路由分组已满时，即使总量恰好匹配仍不认定归因完整', t => {
  const { summarize, record, call, cloud } = example(t);
  // 50 是采集命令的单页上限，回读满页不能证明没有截断。
  const routes = Array.from({length:50},(_,i) => '/v1/route-' + i);
  record.operations = routes.map(route => JSON.stringify({...call,route})).join('\n');
  cloud.routes.calculations[0].aggregates = routes.map(groupKey => ({groupKey,value:1,sampleInterval:1}));
  Object.assign(cloud.project,{requests:50,queries:100,rowsRead:150,rowsWritten:50});
  const {summary:[row]} = summarize();
  assert.equal(row.quality,'reference');
});

test('双版报告必须有成功的对照作业，不能仅凭候选和一份失败记录完成配对', t => {
  const { root, save, job, summarize } = example(t);
  summarize();
  mkdirSync(join(root,'v12/8-1'),{recursive:true});
  save('v12/versions.json',[{id:'other'}]);
  save('v12/8-1/job.json',{...job,databaseId:8,conclusion:'cancelled'});
  const result = spawnSync(process.execPath,['test/benchmark-summary.mjs',root]);
  assert.equal(result.status,1);
  const data = JSON.parse(readFileSync(join(root,'summary.json')));
  assert.equal(data.failures[0].ref,'8-1');
});
