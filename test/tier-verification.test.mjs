import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { checkSpace, level, render } from '../actions/verify/summary.mjs';

test('只有普通和当天已验收的发布可以走轻量', () => {
  for (const reason of ['manual','rollout','bootstrap','history','catchup','daily']) {
    assert.equal(level(reason),'full');
  }
  for (const reason of ['regular','covered']) assert.equal(level(reason),'light');
  for (const reason of [null,'skip','constructor']) assert.throws(()=>level(reason));
});

test('轻量不清盘，完整仅在估算不足时清理并复查', () => {
  let count = 0;
  const clean = () => { count++; };
  assert.equal(checkSpace('light',100,()=>1,clean),false);
  assert.equal(checkSpace('full',100,()=>2**32,clean),false);
  assert.equal(count,0);
  assert.equal(checkSpace('full',100,()=>count ? 2**32 : 0,clean),true);
  assert.equal(count,1);
  assert.throws(()=>checkSpace('full',100,()=>0,clean),/空间不足/);
  assert.equal(count,2);
});

test('摘要只输出筛选后的级别、汇总值和固定原因', () => {
  const stats = { level:'light',reason:'covered',archives:2,privateCount:6,snapshotMs:1,
    platforms:2,partialPlatforms:0,dependencyOnly:[],
    headsMs:3,streamMs:8,streamBytes:1024,probeMs:6,runtimeMs:0,proxyBytes:1024,
    cleaned:false,cleanupMs:0,raw:'private-marker' };
  const summary = render(stats,1234);
  assert.match(summary,/2.00 KiB/);
  assert.match(summary,/轻量/);
  assert.match(summary,/1.23 秒/);
  assert.doesNotMatch(summary,/private-marker/);
  const partial = {...stats,partialPlatforms:2,dependencyOnly:['linux','darwin']};
  assert.match(render(partial,1234),/没有成功的系统根产物/);
  assert.throws(()=>render({...partial,partialPlatforms:1},1234),/范围不一致/);
  assert.throws(()=>render({...stats,archives:'secret'},1));
  assert.throws(()=>render({...stats,level:'full'},1));
});

test('恢复计划沿用冻结级别。轻量只复制双平台探针，完整额外复制两个闭包', t => {
  const dir = mkdtempSync(join(tmpdir(), 'verify-action-'));
  t.after(()=>rmSync(dir,{recursive:true,force:true}));
  const data = join(dir,'verification');
  mkdirSync(data);
  const file = name => join(dir,name);
  const put = (name,body)=>writeFileSync(file(name),body,{mode:0o700});
  const read = name=>readFileSync(file(name),'utf8');
  const env = {...process.env,PATH:dir+':'+process.env.PATH,RUNNER_TEMP:dir,
    NIXCACHE_EXPECT_SYSTEMS:'x86_64-linux,aarch64-darwin',NIXCACHE_PROXY_URL:'http://127.0.0.1:37515',
    GITHUB_OUTPUT:file('out'),GITHUB_STEP_SUMMARY:file('summary'),VERIFY_START:String(Date.now())};
  put('nixcache','#!/bin/sh\nprintf "%s\\n" "$*" >> "$RUNNER_TEMP/calls"\n');
  put('curl','#!/bin/sh\necho \'{"nar_bytes":1024}\'\n');
  const summary = mode=>execFileSync(process.execPath,['actions/verify/summary.mjs',mode],{env});
  for (const [reason,mode,only] of [
    ['regular','light',[]],['daily','full',[]],['daily','full',['x86_64-linux']],
    ['daily','full',['x86_64-linux','aarch64-darwin']],
  ]) {
    put('calls','');
    put('out','');
    put('summary','');
    const plan = {verification:reason};
    if (mode === 'light') put('plan.json',JSON.stringify(plan));
    else put('publication.json',JSON.stringify({plan}));
    summary('level');
    assert.equal(read('out'),'level='+mode+'\n');
    put('verification/stats.json', JSON.stringify({level:mode,reason,peakBytes:1,archives:2,
      platforms:2,partialPlatforms:only.length,dependencyOnly:only,
      privateCount:2,streamMs:1,streamBytes:0,headsMs:1,snapshotMs:1}));
    // 夹具只执行下载和摘要，绝不清理宿主机。
    execFileSync('bash',['actions/verify/download.sh',data],{env});
    const calls = read('calls').trim().split('\n');
    assert.equal(calls.length,mode === 'light' ? 2 : 4-only.length);
    for (const system of only) assert.ok(calls.filter(c=>c.includes(system)).every(c=>c.includes('--probe-only')));
    assert.equal(calls.filter(s=>s.includes('--probe-only')).length,2);
    assert.equal(new Set(calls.map(c=>c.split('--to ')[1])).size,calls.length);
    summary('report');
    assert.match(read('summary'),/1.00 KiB/);
  }
});
