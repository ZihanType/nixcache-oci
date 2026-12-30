import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { checkSpace, level, render } from '../actions/verify/summary.mjs';

test('只有普通和当天已验收的发布可以走增量', () => {
  for (const reason of ['manual','rollout','bootstrap','history','catchup','daily']) {
    assert.equal(level(reason),'full');
  }
  for (const reason of ['regular','covered']) assert.equal(level(reason),'incremental');
  for (const reason of [null,'skip','constructor']) assert.throws(()=>level(reason));
});

test('增量不清盘，完整仅在估算不足时清理并复查', () => {
  let count = 0;
  const clean = () => { count++; };
  assert.equal(checkSpace('incremental',100,()=>1,clean),false);
  assert.equal(checkSpace('full',100,()=>2**32,clean),false);
  assert.equal(count,0);
  assert.equal(checkSpace('full',100,()=>count ? 2**32 : 0,clean),true);
  assert.equal(count,1);
  assert.throws(()=>checkSpace('full',100,()=>0,clean),/空间不足/);
  assert.equal(count,2);
});

test('摘要只输出筛选后的级别、汇总值和固定原因', () => {
  const stats = { level:'incremental',reason:'covered',archives:2,privateCount:6,snapshotMs:1,
    privatePaths:8,blobChecks:6,manifestChecks:6,
    platforms:2,partialPlatforms:0,dependencyOnly:[],
    headsMs:3,streamMs:8,streamBytes:1024,probeMs:6,runtimeMs:0,proxyBytes:1024,
    cleaned:false,cleanupMs:0,raw:'private-marker' };
  const summary = render(stats,1234);
  assert.match(summary,/2.00 KiB/);
  assert.match(summary,/8 条路径，6 份归档/);
  assert.match(summary,/正文 6 次，受控清单 6 次/);
  assert.match(summary,/增量/);
  assert.match(summary,/1.23 秒/);
  assert.doesNotMatch(summary,/private-marker/);
  const partial = {...stats,partialPlatforms:2,dependencyOnly:['linux','darwin']};
  assert.match(render(partial,1234),/没有成功的系统根产物/);
  assert.throws(()=>render({...partial,partialPlatforms:1},1234),/范围不一致/);
  assert.throws(()=>render({...stats,archives:'secret'},1));
  assert.throws(()=>render({...stats,manifestChecks:'secret'},1));
  assert.throws(()=>render({...stats,level:'full'},1));
});

test('验收只读取原快照的附件和级别，缺件或平台来源变更绝不切换至最新内容', t => {
  const dir = mkdtempSync(join(tmpdir(), 'verify-action-'));
  t.after(()=>rmSync(dir,{recursive:true,force:true}));
  const file = name => join(dir,name);
  const put = (name,body)=>writeFileSync(file(name),body,{mode:0o700});
  const read = name=>readFileSync(file(name),'utf8');
  const env = {...process.env,PATH:dir+':'+process.env.PATH,RUNNER_TEMP:dir,ROUND:'2',
    GITHUB_ACTION_PATH:resolve('actions/verify'),GITHUB_RUN_ATTEMPT:'4',GITHUB_RUN_ID:'123',
    GITHUB_REPOSITORY:'owner/ci',CACHE_REPO:'owner/cache',OBSERVE:'true',PUBLIC_KEY:'pub',CACHE_TOKEN:'token',ARTIFACT_KEY:'key',RECEIPT_ATTEMPTS:'{"x86_64-linux":1}',
    GITHUB_STEP_SUMMARY:file('summary')};
  put('gh',`#!/usr/bin/env bash
[[ "$*" == *"--name nixcache-snapshot-attempt-2"* && -z "$MISSING" ]] || exit 2
echo ciphertext > "$RUNNER_TEMP/snapshot.enc"
`);
  put('nixcache',`#!/usr/bin/env bash
set -eu
if [[ "$1 $2" == 'artifact seal' ]]; then cp "$4" "$5"; exit 0; fi
[[ "$1" == snapshot && "$*" == *"--round 2"* ]]
case "$2" in
  restore) echo '{"round":2,"attempts":{"x86_64-linux":1},"level":"full","reason":"daily","peakBytes":1,"archives":1,"platforms":1,"partialPlatforms":1,"dependencyOnly":["x86_64-linux"]}';;
  verify)
    if [[ -n "\${RECOVERED:-}" ]]; then
      while [[ "$1" != --diagnostic-output ]]; do shift; done
      echo 'private-retry' > "$2"
    fi
    if [[ -n "\${FAULT:-}" ]]; then
      echo encrypted > "$RUNNER_TEMP/verify-diagnostic.enc"
      echo '{"privateCount":2,"privatePaths":2,"blobChecks":2,"manifestChecks":2,"streamBytes":0,"proxyBytes":0,"headsMs":5,"snapshotMs":1,"faults":{"missing":1,"conflict":1,"authentication":0,"transient":0,"timeout":0,"private":"private-input"}}'
      exit 1
    fi
    echo '{"privateCount":2,"privatePaths":2,"blobChecks":2,"manifestChecks":2,"streamMs":1,"streamBytes":0,"headsMs":1,"snapshotMs":1,"probeMs":1,"runtimeMs":0,"proxyBytes":1024,"private":"private-input"}';;
  *) exit 1;;
esac
`);
  const run = extra => execFileSync('bash',['actions/verify/download.sh'],{env:{...env,...extra},stdio:'pipe'});
  assert.throws(()=>run({MISSING:'1'}));
  assert.throws(()=>run({RECEIPT_ATTEMPTS:'{"x86_64-linux":2}'}));
  run();
  assert.match(read('summary'),/1.00 KiB/);
  assert.match(read('summary'),/没有成功的系统根产物/);
  assert.equal(existsSync(file('verification-diagnostic.enc')),false);
  run({RECOVERED:'1',OBSERVE:'false'});
  assert.equal(read('verification-diagnostic.enc').trim(),'private-retry');
  assert.equal(existsSync(file('repair')),false);
  assert.doesNotMatch(read('summary'),/private-retry/);
  assert.throws(()=>run({FAULT:'1'}));
  assert.match(read('summary'),/验收失败.*缺失 1.*内容冲突 1/);
  assert.doesNotMatch(read('summary'),/private-input|ciphertext/);
  assert.equal(read('repair/snapshot.enc').trim(), 'ciphertext');
  assert.equal(read('repair/verify-diagnostic.enc').trim(), 'encrypted');
  const action = readFileSync('actions/verify/action.yml','utf8');
  assert.match(action, /nixcache-repair-attempt-.*github.run_attempt/);
  assert.match(action, /RECEIPT_ATTEMPTS: .*inputs.receipt-attempts/);
  assert.doesNotMatch(action,/BASELINE_TAG|session\.sh|nixcache-inputs|publication inspect/);
});
