import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

function runner(t, action) {
  const dir = mkdtempSync(join(tmpdir(), 'publication-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const put = (file, contents) => writeFileSync(join(dir, file), contents, {mode:0o700});
  const read = file => readFileSync(join(dir, file), 'utf8');
  const env = {
    PATH: dir + ':' + process.env.PATH, RUNNER_TEMP: dir,
    GITHUB_OUTPUT:join(dir,'output'), GITHUB_REPOSITORY:'owner/test',
    GITHUB_RUN_ID:'101', GITHUB_RUN_ATTEMPT:'2', GITHUB_ACTION_PATH:resolve('actions',action),
    NIXCACHE_EXPECT_SYSTEMS:'x86_64-linux', NIXCACHE_OBSERVE:'true',
    GITHUB_STEP_SUMMARY:join(dir,'summary'), METRICS:'true',NIXCACHE_RECEIPT_ATTEMPTS:'{"x86_64-linux":1}'
  };
  put('output','');
  put('nixcache',`#!/usr/bin/env bash
set -eu
case "$1 \${2-}" in
  "artifact open") cp "$4" "$5";;
  "artifact seal")
    if [[ $3 == sample ]]; then test -z "\${NIXCACHE_INPUT_ID:-}"; fi
    cp "$4" "$5";;
  "artifact check-key") ;;
  "capture --build-session")
    if [[ -f "$RUNNER_TEMP/omit-fixture" ]]; then exit 0; fi
    if [[ -f "$RUNNER_TEMP/empty-fixture" ]]; then
      echo empty > "$NIXCACHE_BUILD_SESSION/empty"
    else
      cp "$RUNNER_TEMP/raw" "$NIXCACHE_OUTPUT_RECEIPT"
    fi;;
  "publish-close " | "publish-close --input-id-file") ;;
  "finish-round --receipts-dir")
    test -f "$RUNNER_TEMP/receipts/receipt-x86_64-linux.enc"
    test ! -f "$RUNNER_TEMP/receipts/receipt-aarch64-darwin.enc"
    echo '{"attempt":2,"failed":true,"attempts":{"x86_64-linux":1},"receipts":{"x86_64-linux":"private"}}' > "$RUNNER_TEMP/round.json"
    exit 1;;
  *) exit 2;;
esac
`);
  put('gh',`#!/usr/bin/env bash
set -eu
case "$*" in
  *--name*nixcache-inputs*) echo input > "$RUNNER_TEMP/input.enc";;
  *--name*nixcache-receipt-x86_64-linux-attempt-1*) echo '{}' > "$RUNNER_TEMP/x86_64-linux/receipt-x86_64-linux.enc";;
  *--name*nixcache-receipt-aarch64-darwin-attempt-2*) exit 1;;
  *) exit 2;;
esac
`);
  return {dir,read,put,env};
}

test('收尾按各自原尝试取附件，丢失平台不阻止有效回执传给验收', t => {
  const {read,env} = runner(t,'finish');
  env.ROUND = '2';
  env.NIXCACHE_RECEIPT_ATTEMPTS = '{"x86_64-linux":1,"aarch64-darwin":2}';
  env.NIXCACHE_EXPECT_SYSTEMS = 'x86_64-linux,aarch64-darwin';
  const result=spawnSync('bash',['actions/finish/finish.sh'],{env,encoding:'utf8'});
  assert.equal(result.status,0,result.stderr);
  assert.match(read('output'),/^systems=x86_64-linux$/m);
  assert.match(read('output'),/^attempts=\{"x86_64-linux":1\}$/m);
  assert.match(read('output'),/^failed=true$/m);
  assert.doesNotMatch(read('output')+read('summary')+result.stdout+result.stderr,/private/);
});

for (const outcome of ['complete','partial','empty']) {
  test('签名回执交付前区分有产物、无产物和统计缺失 '+outcome, t => {
    const {dir,read,put,env} = runner(t,'capture');
    const observe = outcome === 'complete';
    const partial = outcome === 'partial' ? {derivations:['fixture'],outputs:['missing']} : undefined;
    const capture = {paths:[],runtime:[],partial,restores:{private:'private-original'},
      private:{private:{entry:{nar_digest:partial?'private-replacement':'private-original'}}}};
    const raw=JSON.stringify({system:'x86_64-linux',capture,outcomes:{}});
    if (outcome === 'empty') put('empty-fixture','');
    put('raw',raw);
    put('input-id','test');
    put('reused.json','{}');
    put('stream.jsonl','');
    put('receipt.json',raw);
    if (observe) put('reuse-evidence.json','{"before":[]}');
    Object.assign(env,{NIXCACHE_SYSTEM:'x86_64-linux',NIXCACHE_BUILD_SESSION:dir,INPUT_ID_FILE:join(dir,'input-id'),
      NIXCACHE_METADATA_CACHE_DIR:join(dir,'metadata'),NIXCACHE_OUTPUT_RECEIPT:join(dir,'receipt-x86_64-linux.json'),
      BUILD_JSON:join(dir,'build.json')});
    const script=readFileSync('actions/capture/action.yml','utf8').split('    - name: 捕获并上传签名产物')[1]
      .split('      run: |\n')[1].split('\n    - name:')[0].replace(/^        /gm,'');
    put('capture.sh',script);
    const result=spawnSync('bash',[join(dir,'capture.sh')],{env,encoding:'utf8'});
    assert.equal(result.status,0,result.stderr);
    assert.equal(existsSync(env.NIXCACHE_OUTPUT_RECEIPT),false);
    assert.equal(read('output'),'result='+outcome+'\n');
    if (outcome === 'empty') {
      assert.equal(existsSync(join(dir,'receipt-x86_64-linux.enc')),false);
      return;
    }
    assert.equal(read('receipt-x86_64-linux.enc'),raw);
    assert.equal(read('summary').includes('新归档身份'),outcome === 'partial');
    assert.doesNotMatch(read('summary'),/private/);
    assert.equal(existsSync(join(dir,'sample-x86_64-linux.enc')),observe);
    if (!observe) return assert.match(result.stdout,/::warning::/);
    put('round.json',JSON.stringify({receipts:{'x86_64-linux':raw},renewed_at:1796054400}));
    env.GITHUB_ACTION_PATH=resolve('actions/finish');
    env.NIXCACHE_PREWARM='true';
    const record=spawnSync('bash',['actions/finish/observe.sh'],{env,encoding:'utf8'});
    assert.equal(record.status,0,record.stderr);
    assert.deepEqual(JSON.parse(read('observation.enc')),{
      measuredAt:'2026-11-30T16:00:00.000Z',purpose:'prewarm',
      platforms:[{system:'x86_64-linux',paths:[],timing:{buildMs:null,finishMs:null,uploadBytes:null,
        overlapMs:null,latencyMs:[],unknown:0}}],missing:[]});
  });
}

test('仅重试验收不下载构建输入，不开启新一轮发布或续期', t => {
  const {read,put,env}=runner(t,'finish');
  env.ROUND='1';
  put('gh','#!/bin/sh\nexit 1\n');
  put('nixcache','#!/bin/sh\nexit 1\n');
  const result=spawnSync('bash',['actions/finish/finish.sh'],{env,encoding:'utf8'});
  assert.equal(result.status,0,result.stderr);
  assert.match(read('output'),/^retry=true$/m);
});

test('成功退出但没有明确的空捕获标识时，不能把丢失回执解释为没有产物', t => {
  const {dir,put,env}=runner(t,'capture');
  put('input-id','test');
  put('omit-fixture','');
  Object.assign(env,{NIXCACHE_SYSTEM:'x86_64-linux',NIXCACHE_BUILD_SESSION:dir,INPUT_ID_FILE:join(dir,'input-id'),
    NIXCACHE_OUTPUT_RECEIPT:join(dir,'receipt-x86_64-linux.json'),BUILD_JSON:join(dir,'build.json')});
  const script=readFileSync('actions/capture/action.yml','utf8').split('    - name: 捕获并上传签名产物')[1]
    .split('      run: |\n')[1].split('\n    - name:')[0].replace(/^        /gm,'');
  put('capture.sh',script);
  const result=spawnSync('bash',[join(dir,'capture.sh')],{env,encoding:'utf8'});
  assert.notEqual(result.status,0,result.stderr);
});
test('部分回执的首次冻结只交付密文，重跑按真实构建轮次取件并恢复级别', t => {
  const {dir,read,put,env} = runner(t,'freeze');
  Object.assign(env, {ROUND:'2', RETRY:'false', REASON:'daily', SYSTEMS:'x86_64-linux,aarch64-darwin'});
  put('round.json','private-input');
  put('nixcache',`#!/usr/bin/env bash
set -eu
case "$1 $2" in
  "snapshot freeze")
    [[ "$GITHUB_RUN_ATTEMPT" == 2 && "$*" == *"--reason daily"* ]]
    test -s round.json
    echo ciphertext > snapshot.enc;;
  "snapshot restore")
    [[ "$*" == *"--round 2"* && "$(cat snapshot.enc)" == ciphertext ]]
    echo '{"level":"full","attempts":{"x86_64-linux":1},"round":2,"failed":true,"complete":false,"frozenAt":1796054400}';;
  *) exit 2;;
esac
`);
  put('gh',`#!/usr/bin/env bash
set -eu
[[ "$*" == *"--name nixcache-snapshot-attempt-2"* && "$GITHUB_RUN_ATTEMPT" == 3 ]]
echo ciphertext > snapshot.enc
`);
  const run = () => spawnSync('bash',['actions/freeze/freeze.sh'],{env,encoding:'utf8'});
  const first = run();
  assert.equal(first.status,0,first.stderr);
  const expected = read('output');
  for (const line of ['level=full','systems=x86_64-linux','round=2','attempts={"x86_64-linux":1}',
    'failed=true','complete=false','frozen-at=1796054400']) assert.ok(expected.split('\n').includes(line),expected);
  assert.doesNotMatch(expected+first.stdout+first.stderr,/private-input|ciphertext/);
  rmSync(join(dir,'round.json'));
  rmSync(join(dir,'snapshot.enc'));
  put('output','');
  Object.assign(env,{RETRY:'true',REASON:'',GITHUB_RUN_ATTEMPT:'3'});
  assert.equal(run().status,0);
  assert.equal(read('output'),expected);
  const action = readFileSync('actions/freeze/action.yml','utf8');
  assert.match(action,/if: .*inputs\.retry != 'true'[\s\S]+upload-artifact@[\s\S]+path: .*snapshot\.enc\n +retention-days: 2/);
  assert.doesNotMatch(action,/overwrite:|round\.json/);
});

test('回执核对与续期分开计量，复用重试缺失读写值时只标该项和总量未知', t => {
  const {dir,read,put,env}=runner(t,'finish');
  const reuse = {kind:'worker',at:1,status:200,route:'/v1/reuse',d1:{queries:5,read:16,written:1}};
  const renew = {...reuse,route:'/v1/renew',d1:{queries:6,read:13,written:4}};
  put('renewal.private',[reuse,{...reuse,status:null,d1:null},renew,{...reuse,route:'/v1/index'}]
    .map(row=>JSON.stringify(row)).join('\n'));
  const result=spawnSync('node',['actions/report/stage.mjs','renewal','end','0'],{env,encoding:'utf8'});
  assert.equal(result.status,0,result.stderr);
  const report=JSON.parse(read('renewal-timing.json'));
  assert.equal(report.total.worker,4);
  assert.equal(report.total.written,null);
  assert.equal(report.byOperation.reuse.worker,2);
  assert.equal(report.byOperation.reuse.read,null);
  assert.equal(report.byOperation.renew.written,4);
  assert.match(read('summary'),/复用登记\|2\|未知\|未知\|未知/);
  assert.match(read('summary'),/统一续期\|1\|6\|13\|4/);
  assert.doesNotMatch(read('summary'),/\/v1\//);
});

test('收尾错误的代理阶段和缺口计数只交给加密诊断', t => {
  const {dir,read,put,env}=runner(t,'capture');
  env.NIXCACHE_BUILD_SESSION=dir;
  const detail={stage:'reconcile',missing:17,unproven:3};
  put('capture-failure.json',JSON.stringify(detail));
  const result=spawnSync('bash',['actions/private-run.sh','capture','false'],{env,encoding:'utf8'});
  assert.equal(result.status,1);
  assert.doesNotMatch(result.stdout+result.stderr+read('output'),/reconcile|unproven/);
  assert.deepEqual(JSON.parse(read('capture-diagnostic.enc').trim()).captureFailure,detail);
});
