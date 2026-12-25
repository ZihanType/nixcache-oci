import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createHash } from 'node:crypto';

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
    PUBLISH_JOB:'publish', METRICS:'true',NIXCACHE_RECEIPT_ATTEMPTS:'{"x86_64-linux":1}'
  };
  put('output','');
  put('nixcache',`#!/usr/bin/env bash
set -eu
case "$1 $2" in
  "artifact open") cp "$4" "$5";;
  "artifact seal")
    if [[ $3 == sample ]]; then test -z "\${NIXCACHE_INPUT_ID:-}"; fi
    cp "$4" "$5";;
  "artifact check-key") ;;
  "capture --path")
    if [[ -f "$RUNNER_TEMP/empty-fixture" ]]; then
      echo empty > "$NIXCACHE_EMPTY_CAPTURE_FILE"
    else
      cp "$RUNNER_TEMP/raw" "$NIXCACHE_OUTPUT_RECEIPT"
    fi;;
  "promote --plan") echo '{}' > "$3";;
  *) exit 2;;
esac
`);
  put('gh',`#!/usr/bin/env bash
set -eu
case "$*" in
  api*artifacts*) echo "$ARTIFACTS";;
  api*jobs*) echo "$JOBS";;
  *--name*nixcache-publication*) echo '{}' > "$RUNNER_TEMP/publication.enc";;
  *--name*nixcache-plan*) echo '{}' > "$RUNNER_TEMP/plan.enc";;
  *--name*nixcache-inputs*) echo input > "$RUNNER_TEMP/input.enc";;
  *--name*nixcache-receipt*) echo '{}' > "$RUNNER_TEMP/receipt-x86_64-linux.enc";;
  *) exit 2;;
esac
`);
  return {dir,read,put,env};
}

for (const [names, prior, operation] of [
  [['nixcache-plan-attempt-1','nixcache-publication-attempt-1'],'success','published'],
  [['nixcache-plan-attempt-1'],'failure','recover'],
  [[], 'skipped','commit'], [[], 'failure',''], [[], 'success',''], [[], null,'']
]) {
  test(`发布入口按原凭据选择操作 ${names} / ${prior} → ${operation || '拒绝'}`, t => {
    const {read,env} = runner(t,'promote');
    env.ARTIFACTS = JSON.stringify([{artifacts:names.map(name=>({name}))}]);
    env.JOBS = JSON.stringify([{jobs:prior?[{run_attempt:1,name:'publish',conclusion:prior,steps:[{}]}]:[]}]);
    const result = spawnSync('bash',['actions/promote/prepare.sh'],{env,encoding:'utf8'});
    assert.equal(result.status,operation ? 0 : 1,result.stderr);
    assert.equal(read('output'),'attempt=1\n'+(operation ? 'operation='+operation+'\n' : ''));
  });
}

test('新构建回执可以创建新计划，仅重跑发布仍读取原记录', t => {
  const {read,env,put} = runner(t,'promote');
  env.ARTIFACTS = JSON.stringify([{artifacts:[{name:'nixcache-publication-attempt-1'}]}]);
  env.NIXCACHE_RECEIPT_ATTEMPTS = '{"x86_64-linux":2}';
  const prepare = () => spawnSync('bash',['actions/promote/prepare.sh'],{env,encoding:'utf8'});
  assert.equal(prepare().status,0);
  assert.equal(read('output'),'attempt=2\noperation=commit\n');
  env.GITHUB_RUN_ATTEMPT = '3';
  env.NIXCACHE_EXPECT_SYSTEMS = 'aarch64-darwin,x86_64-linux';
  env.NIXCACHE_RECEIPT_ATTEMPTS = '{"x86_64-linux":2,"aarch64-darwin":1}';
  env.ARTIFACTS = JSON.stringify([{artifacts:[{name:'nixcache-publication-attempt-2'}]}]);
  put('output','');
  assert.equal(prepare().status,0);
  assert.equal(read('output'),'attempt=2\noperation=published\n');
  for (const attempts of [{}, {'x86_64-linux':1}, ...[0,4,1.5,'2'].map(n=>({'x86_64-linux':n,'aarch64-darwin':1}))]) {
    env.NIXCACHE_RECEIPT_ATTEMPTS = JSON.stringify(attempts);
    assert.notEqual(prepare().status,0);
  }
});

for (const outcome of ['complete','partial','empty']) {
  test('签名回执交付前区分有产物、无产物和统计缺失 '+outcome, t => {
    const {dir,read,put,env} = runner(t,'capture');
    const observe = outcome === 'complete';
    const partial = outcome === 'partial' ? {derivations:['fixture'],outputs:['missing']} : undefined;
    const raw=JSON.stringify({system:'x86_64-linux',capture:{paths:[],runtime:[],partial},outcomes:{}});
    if (outcome === 'empty') put('empty-fixture','');
    put('raw',raw);
    put('input-id','test');
    put('reused.json','{}');
    if (observe) put('reuse-evidence.json','{"before":[]}');
    Object.assign(env,{NIXCACHE_SYSTEM:'x86_64-linux',SIGNING_KEY:'fixture',INPUT_ID_FILE:join(dir,'input-id'),
      NIXCACHE_METADATA_CACHE_DIR:join(dir,'metadata'),NIXCACHE_OUTPUT_RECEIPT:join(dir,'receipt-x86_64-linux.json'),
      PROBE:'',PATHS_INPUT:'test',BUILD_JSON:''});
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
    assert.equal(existsSync(join(dir,'sample-x86_64-linux.enc')),observe);
    if (!observe) return assert.match(result.stdout,/::warning::/);
    const digest='sha256:'+createHash('sha256').update(raw).digest('hex');
    put('publication.json',JSON.stringify({plan:{receipts:{[digest]:raw}},committed:'2026-11-30T16:00:00Z'}));
    env.GITHUB_ACTION_PATH=resolve('actions/promote');
    env.NIXCACHE_PREWARM='true';
    const record=spawnSync('bash',['actions/promote/observe.sh'],{env,encoding:'utf8'});
    assert.equal(record.status,0,record.stderr);
    assert.deepEqual(JSON.parse(read('observation.enc')),{
      measuredAt:'2026-11-30T16:00:00Z',purpose:'prewarm',
      platforms:[{system:'x86_64-linux',paths:[]}],missing:[]});
  });
}
