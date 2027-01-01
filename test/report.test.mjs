import assert from 'node:assert/strict';
import test from 'node:test';
import { formatSize, renderReport, renderUploadReport } from '../actions/report/format.mjs';

test('大小只显示自动进位的 KB/MB/GB，保存格式不另行解压估算', () => {
  for (const [bytes, text] of [[0, '0 KB'], [1, '0.001 KB'], [1024, '1.00 KB'], [1024 ** 2 - 1, '1.00 MB'], [1024 ** 2, '1.00 MB'], [1024 ** 3, '1.00 GB'], [1024 ** 4, '1.00 TB']]) assert.equal(formatSize(bytes), text);
  assert.throws(() => formatSize(-1));
});

test('存储 Summary 只显示占用和采集时间，注意事项置底，不因不可观测占用标不完整', () => {
  const report = { repository:'fixture/cache', startedAt:'2026-12-02T23:59:00Z', measuredAt:'2026-12-03T00:00:00Z', inventory:{ totalBytes:3072, complete:true, issues:[], categories:[{id:'A',label:'当前 NAR',bytes:2048,objects:1},{id:'B',label:'待处理 NAR',bytes:1024,objects:1}] } };
  const summary = renderReport(report);
  assert.ok(summary.includes("GHCR 可核算占用<sup>1, 2</sup>"));
  assert.match(summary, /\*\*3\.00 KB\*\*/);
  assert.match(summary, /当前 NAR\|2\.00 KB/);
  assert.match(summary, /待处理 NAR\|1\.00 KB/);
  assert.doesNotMatch(summary, /mermaid|pie|可核算总量 =|A \+ B/);
  assert.equal((summary.match(/<sub>/g) ?? []).length, 1);
  assert.equal((summary.match(/<br>/g) ?? []).length, 1);
  // GitHub 会把源码换行也变为 br，已有 br 时不能再附加源码换行。
  assert.doesNotMatch(summary.slice(summary.indexOf('<sub>'),summary.indexOf('</sub>')), /\n/);
  assert.ok(summary.indexOf('<sub>¹ 存在不可观测占用') > summary.indexOf('|待处理 NAR|'));
  assert.match(summary, /<br>² 所有对象按内容摘要在整个包内去重/);
  assert.match(summary, /采集时间：2026-12-02T23:59:00Z 至 2026-12-03T00:00:00Z/);
  assert.doesNotMatch(summary, /上传来源|本次实际上传|统计不完整/);
  assert.doesNotMatch(summary, /字节|GiB|未压缩 NAR/);
  assert.throws(() => renderReport({ ...report, inventory:{...report.inventory,totalBytes:1} }), /分类之和/);
});

test('上传 Summary 单独显示发送量、来源与缺失原因，并转义外部文本', () => {
  const summary = renderUploadReport({uploads:{bytes:1024,complete:false,issues:['缺失|<记录>'],sources:[{label:'GC|<元数据>',bytes:1024,complete:false}]}});
  assert.match(summary, /至少 1\.00 KB/);
  assert.match(summary, /GC&#124;&lt;元数据&gt;/);
  assert.match(summary, /缺失&#124;&lt;记录&gt;/);
  assert.doesNotMatch(summary, /可核算占用|存储内容/);
  assert.ok(summary.indexOf('<sub>') > summary.indexOf('|GC'));
});

test('存储故障详情保留在机器报告和日志，Summary 仅显示转义后的概括', () => {
  const summary = renderReport({startedAt:'start', measuredAt:'end', inventory:{
    totalBytes:0, complete:false, categories:[], issues:['元数据|<失败>'],
    failures:[{reference:'sha256:private-object', error:{message:'socket-details'}}],
  }});
  assert.match(summary, /统计不完整/);
  assert.match(summary, /元数据&#124;&lt;失败&gt;/);
  assert.doesNotMatch(summary, /private-object|socket-details/);
});

import { expectedUploadSources, uploadNames } from '../actions/report/summary.mjs';

test('重跑复用任务只计入首次真实执行，重新上传分别统计', () => {
  const job = { name:'构建 aarch64-darwin', steps:[{name:'改名后仍应统计',conclusion:'success'}], started_at:'1', completed_at:'2' };
  const jobs = [{...job,run_attempt:2},{...job,run_attempt:1},{...job,run_attempt:3,started_at:'3',completed_at:'4'}];
  const sources = expectedUploadSources(jobs,{buildPrefix:'构建'});
  assert.deepEqual(sources.map(x=>x.key),['nixcache-upload-build-aarch64-darwin-attempt-1','nixcache-upload-build-aarch64-darwin-attempt-3']);
});

test('首次建包失败和成功重试都应计入，跳过的任务不产生计量', () => {
  const jobs = ['failure', 'success', 'skipped'].map((conclusion, i) => ({
    name: 'init-cache', run_attempt: i + 1, conclusion,
  }));
  const sources = expectedUploadSources(jobs, { prepareJob: 'init-cache' });
  assert.deepEqual(sources.map(source => source.key), [
    'nixcache-upload-prepare-attempt-1', 'nixcache-upload-prepare-attempt-2',
  ]);
});
test('未分配 Runner 单列，运行过或缺少证据仍要求上传计量', () => {
  const job = {name:'Build x86_64-linux · 任意展示名', conclusion:'cancelled', steps:[], runner_id:0, runner_name:'', run_attempt:1};
  const skipped = [];
  const sources = expectedUploadSources([job, {...job,run_attempt:2,runner_id:1},
    {...job,run_attempt:3,steps:[{}]}, {...job,run_attempt:4,steps:undefined},
    {...job,run_attempt:5,conclusion:'success'}], {buildPrefix:'Build'}, skipped);
  assert.deepEqual(skipped, ['x86_64-linux 上传（第 1 次运行）']);
  assert.deepEqual(sources.map(s=>s.key.at(-1)), ['2','3','4','5']);
});

test('公开上传报告拒绝把构建任务名中的配置或摘要当平台', () => {
  const name = 'nixcache-upload-build-x86_64-linux-attempt-1';
  assert.deepEqual(uploadNames([{artifacts:[{name},{name}]}]),[name]);
  for (const suffix of ['my-private-workstation', 'a'.repeat(64), 'x86_64-private']) {
    assert.deepEqual(uploadNames([{artifacts:[{name:'nixcache-upload-build-'+suffix+'-attempt-1'}]}]), []);
    assert.throws(() => expectedUploadSources([{name:'Build '+suffix,run_attempt:1}], {buildPrefix:'Build'}),
      {message:'未知构建平台'});
  }
});

test('统一发布和构建日志按实际尝试分别汇总，报告重复字节及生产快照开销', () => {
  const name = 'nixcache-upload-publish-attempt-2';
  assert.deepEqual(uploadNames([{artifacts:[{name}]}]),[name]);
  const sources = expectedUploadSources([{name:'发布',run_attempt:2,conclusion:'success'}],{publishJob:'发布'});
  assert.equal(sources[0].key,name);
  const uploads = {bytes:8192,duplicateBytes:1024,indexBytes:2048,distinctBodies:3,
    complete:true,issues:[],sources:[{...sources[0],complete:true,bytes:2048}]};
  const report = renderUploadReport({uploads});
  assert.match(report,/重复发送 1.00 KB/);
  assert.match(report,/索引与账本 2.00 KB/);
  assert.match(report,/去重后 3/);
  assert.match(renderUploadReport({uploads:{...uploads,complete:false,duplicateBytes:null}}),/重复发送 未知/);
});

test('复用报告按平台排除探针与本地已有路径，未知来源保留在分母，空分母留空', async () => {
  const { renderReuse } = await import('../actions/report/format.mjs');
  const paths = ['private','local','other','unknown','probe'].map((source,i)=>({
    id:'private-value-'+i, source, covered:i<=1, role:source==='probe'?'probe':'runtime', bytes:(i+1)*100
  }));
  const row = {system:'x86_64-linux',paths};
  const systems = ['x86_64-linux','aarch64-darwin','riscv64-linux'];
  assert.match(renderReuse({systems,platforms:[{...row,system:'riscv64-linux'}],missing:[]}),/riscv64-linux/);
  const summary = renderReuse({systems,platforms:[row,{system:'aarch64-darwin',paths:paths.slice(4)}],missing:[]});
  assert.match(summary,/x86_64-linux.*50.00%.*30.00%.*33.33%.*12.50%.*66.67%.*50.00%.*1/);
  assert.match(summary,/aarch64-darwin.*未知/);
  assert.doesNotMatch(summary,/private-value/);
  assert.throws(()=>renderReuse({systems,platforms:[{...row,system:'private-name'}],missing:[]}));
});

import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { operations } from '../actions/report/performance.mjs';

test('阶段汇总只公开 GHCR 请求、不同资源数、实际重试和等待，不保留资源标识', t => {
  const dir = mkdtempSync(join(tmpdir(), 'nixcache-operations-'));
  t.after(() => rmSync(dir, {recursive: true, force: true}));
  const file = join(dir, 'requests.private');
  writeFileSync(file, [
    {at:1,kind:'manifest',key:'private',status:200},
    {at:2,kind:'head',key:'private',status:503},
    {at:3,kind:'wait',retry:true,ms:250},
    {at:4,kind:'head',key:'private',status:200},
    {at:5,kind:'wait',retry:false,ms:50},
  ].map(row=>JSON.stringify(row)).join('\n'));
  const totals = {manifest:1,manifestUnique:1,head:2,headUnique:1,download:0,downloadUnique:0,
    failed:1,write:0,retries:1,waitMs:300};
  assert.deepEqual(operations(file, ()=>'build'), {total:totals,phases:{build:totals}});
});
