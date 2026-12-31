import { createHash } from 'node:crypto';
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const frozen = (body,attempt) => ({body,attempt,digest:'sha256:'+createHash('sha256').update(body).digest('hex')});

function runner(t, action) {
  const dir = mkdtempSync(join(tmpdir(), 'publication-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const put = (file, contents) => writeFileSync(join(dir, file), contents, {mode:0o700});
  const read = file => readFileSync(join(dir, file), 'utf8');
  const env = {
    PATH: dir + ':' + process.env.PATH, RUNNER_TEMP: dir,
    GITHUB_OUTPUT:join(dir,'output'), GITHUB_REPOSITORY:'owner/test',
    GITHUB_RUN_ID:'101', GITHUB_RUN_ATTEMPT:'2', GITHUB_ACTION_PATH:resolve('actions',action),
    EXPECT_SYSTEMS:'x86_64-linux', OBSERVE:'true', PREWARM:'false',
    CACHE_REPO:'owner/cache', CACHE_TOKEN:'fixture-token', ARTIFACT_KEY:'fixture-key', PUBLIC_KEY:'fixture-public',
    NIXCACHE_REPO:'other/cache', NIXCACHE_EXPECT_SYSTEMS:'other-system', NIXCACHE_OBSERVE:'false',
    PUBLISH_JOB:'统一发布', ROUND:'2', INPUT_ATTEMPT:'1', REASON:'daily',
    GITHUB_STEP_SUMMARY:join(dir,'summary'), METRICS:'true',RECEIPT_ATTEMPTS:'{"x86_64-linux":2}'
  };
  put('output','');
  put('nixcache',`#!/usr/bin/env bash
set -eu
[[ "$*" != *"fixture-key"* && "$*" != *"fixture-token"* && -z "\${CACHE_TOKEN-}\${ARTIFACT_KEY-}" ]]
if [[ "$1" == artifact || "$1" == snapshot || "$1" == publication ]]; then
  [[ "$*" == *"--artifact-key-file /dev/fd/7"* && "$(cat /dev/fd/7)" == fixture-key ]]
fi
if [[ "$1 \${2-}" != "artifact check-key" ]]; then
  [[ "$*" == *"--repo owner/cache"* && "$*" == *"--run-repository owner/test"* && "$*" == *"--run-id 101"* ]]
fi
case "$1 \${2-}" in
  "artifact open") cp "$4" "$5";;
  "artifact seal")
    if [[ $3 == sample ]]; then [[ "$*" != *--input-id-file* ]]; fi
    if [[ $3 == receipt ]]; then [[ "$*" == *--input-id-file* && "$*" == *"--system x86_64-linux"* ]]; fi
    cp "$4" "$5";;
  "artifact check-key") ;;
  "capture --build-session")
    [[ "$*" == *"--output-receipt $OUTPUT_RECEIPT"* && "$*" == *"--progress-file"* ]]
    if [[ -f "$RUNNER_TEMP/omit-fixture" ]]; then exit 0; fi
    if [[ -f "$RUNNER_TEMP/empty-fixture" ]]; then
      echo empty > "$BUILD_SESSION/empty"
    else
      cp "$RUNNER_TEMP/raw" "$OUTPUT_RECEIPT"
    fi;;
  "publication prepare")
    [[ "$*" == *"--round 2"* && "$*" == *"--reason daily"* ]]
    [[ "$*" == *"--input-id-file "* && "$*" == *"--public-key fixture-public"* ]]
    [[ "$*" == *"--expect-systems $EXPECT_SYSTEMS"* && "$*" == *"--receipt-attempts $RECEIPT_ATTEMPTS"* ]]
    [[ "$*" == *"--github-token-file /dev/fd/8"* && "$(cat /dev/fd/8)" == fixture-token ]]
    test -s "$RUNNER_TEMP/input-id"
    test -f "$RUNNER_TEMP/receipts/receipt-x86_64-linux.enc"
    test ! -f "$RUNNER_TEMP/receipts/receipt-aarch64-darwin.enc"
    echo private > "$RUNNER_TEMP/plan.enc";;
  "publication commit" | "publication recover")
    [[ "$*" == *"--round 2"* && "$(cat plan.enc)" == private ]]
    cp plan.enc snapshot.enc;;
  "snapshot restore")
    [[ "$*" == *"--round 2"* && "$(cat snapshot.enc)" == private ]]
    echo '{"level":"full","attempts":{"x86_64-linux":2},"round":2,"failed":true,"complete":false,"frozenAt":1796054400}';;
  *) exit 2;;
esac
`);
  put('gh',`#!/usr/bin/env bash
set -eu
[[ "$GH_TOKEN" == fixture-token && -z "\${ARTIFACT_KEY-}" ]]
case "$*" in
  *api*artifacts*) echo '[{"total_count":0,"artifacts":[]}]';;
  *--name*nixcache-inputs-attempt-1*) echo input > "$RUNNER_TEMP/input.enc";;
  *--name*nixcache-receipt-x86_64-linux-attempt-2*) echo '{}' > "$RUNNER_TEMP/x86_64-linux/receipt-x86_64-linux.enc";;
  *--name*nixcache-receipt-aarch64-darwin-attempt-1*) exit 1;;
  *) exit 2;;
esac
`);
  return {dir,read,put,env};
}

test('代理在 ready 前退出，未进入构建也要密封原始日志和错误链', t => {
  const {dir,env,put,read}=runner(t,'proxy');
  Object.assign(env,{OPERATION:'ready', SYSTEM:'aarch64-darwin', PORT:'37515',
    BUILD_TARGETS:join(dir,'targets'), OBSERVE:'false'});
  // 模拟上一步启动的进程已退出。这里使用超出系统 PID 范围的正整数。
  put('nixcache-proxy.pid','99999999\n');
  put('nixcache-proxy.private','private-trace: src/server/build.rs:214');
  put('nixcache-proxy.log','private-stderr');
  const ready=spawnSync('bash',['actions/proxy/session.sh','ready'],{env,encoding:'utf8'});
  assert.equal(ready.status,1);
  assert.match(ready.stderr,/就绪前退出/);
  assert.doesNotMatch(ready.stdout+ready.stderr,/private-trace|private-stderr|fixture-key/);
  const sealed=spawnSync('bash',['actions/proxy/diagnostic.sh'],{env,encoding:'utf8'});
  assert.equal(sealed.status,0,sealed.stderr);
  assert.doesNotMatch(sealed.stdout+sealed.stderr,/private-trace|private-stderr|fixture-key/);
  // 此处的 CLI 替身只复制密封输入，真实加解密由回环测试验证。
  const path=read('output').match(/^diagnostic=(.+\.enc)$/m)[1];
  const content=readFileSync(path,'utf8');
  assert.match(content,/private-trace: src\/server\/build.rs:214/);
  assert.match(content,/private-stderr/);
  assert.doesNotMatch(content,/fixture-key|fixture-token/);
  for (const file of ['nixcache-proxy.private','nixcache-proxy.log']) {
    assert.equal(existsSync(join(dir,file)),false);
  }
});

test('代理启动诊断加密中断，不交付半份密文、旧文件或原文', t => {
  const {env,put,read}=runner(t,'proxy');
  Object.assign(env,{OPERATION:'preload',SYSTEM:'aarch64-darwin'});
  put('nixcache-proxy.log','private-error');
  put('proxy-diagnostic.enc','stale');
  put('nixcache', '#!/usr/bin/env bash\necho partial > "$5"\necho private-failure >&2\nexit 1\n');
  const result=spawnSync('bash',['actions/proxy/diagnostic.sh'],{env,encoding:'utf8'});
  assert.equal(result.status,0);
  assert.match(result.stdout+result.stderr,/::warning::/);
  assert.doesNotMatch(result.stdout+result.stderr,/private-|fixture-key/);
  assert.equal(read('output'),'');
  assert.equal(read('proxy-diagnostic.enc'),'stale');
});

test('收尾按各自原尝试取附件，丢失平台不阻止有效回执传给验收', t => {
  const {read,put,env} = runner(t,'finish');
  const startedAtMs = Date.now()-750;
  put('publication-start.json',JSON.stringify({attempt:2,startedAtMs}));
  env.ROUND = '2';
  env.RECEIPT_ATTEMPTS = '{"x86_64-linux":2,"aarch64-darwin":1}';
  env.EXPECT_SYSTEMS = 'x86_64-linux,aarch64-darwin';
  const ready=spawnSync('bash',['actions/finish/prepare.sh'],{env,encoding:'utf8'});
  assert.equal(ready.status,0,ready.stderr);
  assert.match(read('output'),/^operation=commit$/m);
  assert.equal(read('plan.enc').trim(),'private');
  env.OPERATION='commit';
  const result=spawnSync('bash',['actions/finish/finish.sh'],{env,encoding:'utf8'});
  assert.equal(result.status,0,result.stderr);
  const phase=JSON.parse(read('freeze-timing.json'));
  assert.equal(phase.roundMs,phase.finishedAtMs-startedAtMs);
  assert.match(read('output'),/^systems=x86_64-linux$/m);
  assert.match(read('output'),/^attempts=\{"x86_64-linux":2\}$/m);
  assert.match(read('output'),/^failed=true$/m);
  assert.doesNotMatch(read('output')+read('summary')+result.stdout+result.stderr,/private|\/nix\/store\/|sha256:/);
  const action=readFileSync('actions/finish/action.yml','utf8');
  assert.match(action,/name: nixcache-plan-attempt-.*\n +path: .*plan\.enc\n +retention-days: 2[\s\S]*steps\.save-plan\.outcome == 'success'[\s\S]+finish\.sh[\s\S]+name: nixcache-snapshot-attempt-.*\n +path: .*snapshot\.enc\n +retention-days: 2/);
  assert.doesNotMatch(action,/overwrite:/);
});

for (const outcome of ['complete','partial','empty']) {
  test('签名回执交付前区分有产物、无产物和统计缺失 '+outcome, t => {
    const {dir,read,put,env} = runner(t,'capture');
    const observe = outcome === 'complete';
    const partial = outcome === 'partial' ? {derivations:['fixture'],outputs:['missing']} : undefined;
    const capture = {attempt:2,paths:[],runtime:[],partial,restores:{private:'private-original'},
      private:{private:{entry:{nar_digest:partial?'private-replacement':'private-original'}}}};
    const raw=JSON.stringify({system:'x86_64-linux',capture,outcomes:{}});
    if (outcome === 'empty') put('empty-fixture','');
    put('raw',raw);
    put('input-id','test');
    put('reused.json','{}');
    put('stream.jsonl','');
    put('receipt.json',raw);
    if (observe) put('reuse-evidence.json','{"before":[]}');
    Object.assign(env,{SYSTEM:'x86_64-linux',BUILD_SESSION:dir,INPUT_ID_FILE:join(dir,'input-id'),
      METADATA_CACHE_DIR:join(dir,'metadata'),OUTPUT_RECEIPT:join(dir,'receipt-x86_64-linux.json'),
      BUILD_JSON:join(dir,'build.json')});
    const script=readFileSync('actions/capture/action.yml','utf8').split('    - name: 捕获并上传签名产物')[1]
      .split('      run: |\n')[1].split('\n    - name:')[0].replace(/^        /gm,'');
    put('capture.sh',script);
    const result=spawnSync('bash',[join(dir,'capture.sh')],{env,encoding:'utf8'});
    assert.equal(result.status,0,result.stderr);
    assert.equal(existsSync(env.OUTPUT_RECEIPT),false);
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
    put('snapshot.enc',JSON.stringify({round:{receipts:{'x86_64-linux':frozen(raw,2)}},prepared:{frozen_at:1796054400}}));
    env.GITHUB_ACTION_PATH=resolve('actions/finish');
    env.PREWARM='true';
    const record=spawnSync('bash',['-c','source actions/runtime.sh; run_context; source actions/finish/observe.sh "${context[@]}"'],{env,encoding:'utf8'});
    assert.equal(record.status,0,record.stderr);
    const observation = JSON.parse(read('observation.enc'));
    const {performance,...observed} = observation.platforms[0];
    assert.equal(performance.attempt,2);
    assert.deepEqual({...observation,platforms:[observed]},{
      measuredAt:'2026-11-30T16:00:00.000Z',purpose:'prewarm',
      platforms:[{system:'x86_64-linux',attempt:2,paths:[],timing:{buildMs:null,finishMs:null,uploadBytes:null,
        overlapMs:null,latencyMs:[],unknown:0}}],missing:[]});
  });
}

test('成功退出但没有明确的空捕获标识时，不能把丢失回执解释为没有产物', t => {
  const {dir,put,env}=runner(t,'capture');
  put('input-id','test');
  put('omit-fixture','');
  Object.assign(env,{SYSTEM:'x86_64-linux',BUILD_SESSION:dir,INPUT_ID_FILE:join(dir,'input-id'),
    OUTPUT_RECEIPT:join(dir,'receipt-x86_64-linux.json'),BUILD_JSON:join(dir,'build.json')});
  const script=readFileSync('actions/capture/action.yml','utf8').split('    - name: 捕获并上传签名产物')[1]
    .split('      run: |\n')[1].split('\n    - name:')[0].replace(/^        /gm,'');
  put('capture.sh',script);
  const result=spawnSync('bash',[join(dir,'capture.sh')],{env,encoding:'utf8'});
  assert.notEqual(result.status,0,result.stderr);
});
test('收尾错误的代理阶段和缺口计数只交给加密诊断', t => {
  const {dir,read,put,env}=runner(t,'capture');
  Object.assign(env,{BUILD_SESSION:dir,SYSTEM:'x86_64-linux',INPUT_ID_FILE:join(dir,'input-id')});
  put('input-id','private-input');
  const detail={stage:'reconcile',missing:17,unproven:3};
  put('capture-failure.json',JSON.stringify(detail));
  const result=spawnSync('bash',['actions/private-run.sh','capture','false'],{env,encoding:'utf8'});
  assert.equal(result.status,1);
  assert.doesNotMatch(result.stdout+result.stderr+read('output'),/reconcile|unproven/);
  assert.deepEqual(JSON.parse(read('capture-diagnostic.enc').trim()).captureFailure,detail);
});

test('只读重试优先使用原始发布记录，记录缺失只能从原计划查证，禁止下载旧回执重发', t => {
  for (const op of ['published','recover']) {
    const {env,put,read} = runner(t,'finish');
    Object.assign(env,{GITHUB_RUN_ATTEMPT:'3',OPERATION:op});
    const names = ['nixcache-plan-attempt-2'];
    if (op==='published') names.push('nixcache-snapshot-attempt-2');
    const artifact = op==='published' ? 'snapshot' : 'plan';
    put('gh',`#!/usr/bin/env bash
set -eu
[[ "$GH_TOKEN" == fixture-token && -z "\${ARTIFACT_KEY-}" ]]
case "$*" in
  *api*artifacts*) echo '${JSON.stringify([{total_count:names.length,artifacts:names.map(name=>({name}))}])}';;
  *--name*nixcache-${artifact}-attempt-2*) echo private > ${artifact}.enc;;
  *) exit 2;;
esac
`);
    const run = script => spawnSync('bash',['actions/finish/'+script+'.sh'],{env,encoding:'utf8'});
    const ready = run('prepare');
    assert.equal(ready.status,0,ready.stderr);
    assert.equal(read('output'),'operation='+op+'\n');
    const retry = run('finish');
    assert.equal(retry.status,0,retry.stderr);
    for (const line of ['level=full','systems=x86_64-linux','round=2','attempts={"x86_64-linux":2}',
      'failed=true','complete=false','frozen-at=1796054400']) assert.ok(read('output').split('\n').includes(line));
  }
});

test('没有记录或计划时逐次核实发布未进入提交，缺一份、错用或不完整历史都须停止', t => {
  for (const variant of ['ok','missing','foreign','gap','unknown','truncated']) {
    const {env,put,read,dir} = runner(t,'finish');
    Object.assign(env,{GITHUB_RUN_ATTEMPT:'4'});
    const jobs = [2,3].map(run_attempt=>({run_attempt, name:env.PUBLISH_JOB,runner_id:1,
      status:'completed',conclusion:'failure'}));
    if (variant==='gap') jobs.shift();
    if (variant==='unknown') jobs[0].conclusion='success';
    const files = [2,3].map(n=>({name:'nixcache-preparation-failure-attempt-'+n}));
    if (variant==='missing') files.shift();
    const total_count = files.length + Number(variant==='truncated');
    put('gh',`#!/usr/bin/env bash
set -euo pipefail
[[ "$GH_TOKEN" == fixture-token && -z "\${ARTIFACT_KEY-}" ]]
case "$*" in
  *api*artifacts*) echo '${JSON.stringify([{total_count,artifacts:files}])}';;
  *api*jobs*) echo '${JSON.stringify([{jobs}])}';;
  *--name*nixcache-preparation-failure-attempt-*)
    n=2
    if [[ "$*" == *attempt-3* ]]; then n=3; fi
    jq -ncS --argjson n "$n" '{attempt:${variant==='foreign'?2:'$n'},input:1,round:2,systems:"x86_64-linux",job:"统一发布",receipts:{"x86_64-linux":2}}' > preparation-$n.enc;;
  *--name*nixcache-inputs-attempt-1*) echo input > input.enc;;
  *--name*nixcache-receipt-x86_64-linux-attempt-2*) echo '{}' > x86_64-linux/receipt-x86_64-linux.enc;;
  *) exit 2;;
esac
`);
    const result=spawnSync('bash',['actions/finish/prepare.sh'],{env,encoding:'utf8'});
    assert.equal(result.status===0,variant==='ok',variant+result.stderr);
    assert.equal(existsSync(join(dir,'preparation-4.json')),variant==='ok');
    assert.equal(read('output'),variant==='ok'?'operation=commit\n':'');
  }
});

test('复用报告仅汇总已冻结平台的原尝试，避免把旧样本或私有标识放入公开输出', t => {
  const {dir,read,env,put}=runner(t,'report');
  env.RECEIPT_ATTEMPTS = '{"x86_64-linux":1,"aarch64-darwin":2}';
  const other=JSON.stringify({system:'aarch64-darwin',capture:{attempt:2}});
  const receipt=JSON.stringify({system:'x86_64-linux',capture:{attempt:1,input:'private-input'}});
  put('snapshot-source',JSON.stringify({round:{receipts:{'aarch64-darwin':frozen(other,2),'x86_64-linux':frozen(receipt,1)}},prepared:{frozen_at:1796054400}}));
  put('gh',`#!/usr/bin/env bash
set -eu
case "$*" in
  *--name*nixcache-snapshot-attempt-2*) cp "$RUNNER_TEMP/snapshot-source" "$RUNNER_TEMP/snapshot.enc";;
  *--name*nixcache-receipt-x86_64-linux-attempt-1*) cp "$RUNNER_TEMP/fixture" "$RUNNER_TEMP/sample-x86_64-linux.enc";;
  *) exit 2;;
esac
`);
  put('nixcache',`#!/usr/bin/env bash
set -eu
case "$1 $2" in
  "snapshot restore") echo '{"attempts":{"x86_64-linux":1,"aarch64-darwin":2},"round":2}';;
  "artifact open"|"artifact seal") cp "$4" "$5";;
  *) exit 2;;
esac
`);
  put('fixture',JSON.stringify({system:'x86_64-linux',receipt:'sha256:'+createHash('sha256').update(receipt).digest('hex'),
    paths:[{id:'private-value',role:'build',bytes:10,source:'private',covered:true}]}));
  const run = options=>spawnSync('bash',['actions/report/reuse.sh'],{env:{...env,...options},encoding:'utf8'});
  assert.notEqual(run({RECEIPT_ATTEMPTS:'{"x86_64-linux":2}'}).status,0);
  const result=run();
  assert.equal(result.status,0,result.stderr);
  assert.match(read('summary'),/x86_64-linux.*100.00%/);
  assert.doesNotMatch(read('summary')+result.stdout+result.stderr,/private-value|private-input|sha256/);
  assert.equal(JSON.parse(read('observation.enc')).platforms[0].attempt,1);
  const mismatched = frozen(receipt,2);
  put('snapshot-source',JSON.stringify({round:{receipts:{'aarch64-darwin':frozen(other,2),'x86_64-linux':mismatched}},prepared:{frozen_at:1796054400}}));
  assert.equal(run().status,0);
  assert.deepEqual(JSON.parse(read('observation.enc')).missing,['aarch64-darwin','x86_64-linux']);
});

for (const status of [0, 23]) {
  for (const sealFailure of [false, true]) {
    test(`故障后退出 ${status}，附带诊断加密${sealFailure ? '失败' : '成功'}不改变退出码`, t => {
      const {dir, put, read, env} = runner(t,'gc');
      env.OBSERVE = 'false';
      put('operation', `#!/usr/bin/env bash
set -eu
echo 'synthetic-raw-output'
while (( $# )); do
  if [[ "$1" == --diagnostic-output ]]; then
    printf '%s\\n' 'first: src/one.rs:1' 'second: src/two.rs:2' > "$2"
    exit ${status}
  fi
  shift
done
exit 99
`);
      if (sealFailure) put('nixcache', `#!/usr/bin/env bash
if [[ "$2" == check-key ]]; then exit 0; fi
echo 'synthetic-partial' > "$5"
echo 'synthetic-key' >&2
exit 1
`);
      const result = spawnSync('bash',['actions/private-run.sh','gc','operation'],{env,encoding:'utf8'});
      assert.equal(result.status,status,result.stderr);
      const log = result.stdout + result.stderr;
      assert.doesNotMatch(log,/synthetic|one\.rs|two\.rs|fixture-key|fixture-token/);
      if (sealFailure) {
        assert.match(log,/::warning::无法加密附带诊断/);
        assert.equal(existsSync(join(dir,'gc-diagnostic.enc')),false);
      } else {
        const content = read('gc-diagnostic.enc');
        assert.equal(content.includes('synthetic-raw-output'),status !== 0);
        assert.match(content,/first: src\/one\.rs:1\nsecond: src\/two\.rs:2/);
      }
    });
  }
}

test('正常成功不交付诊断，代理单独发生故障时捕获也保存诊断', t => {
  const {dir,put,read,env} = runner(t,'capture');
  Object.assign(env,{OBSERVE:'false',BUILD_SESSION:dir,SYSTEM:'x86_64-linux',INPUT_ID_FILE:join(dir,'id')});
  const run = () => spawnSync('bash',['actions/private-run.sh','capture','true'],{env,encoding:'utf8'});
  assert.equal(run().status,0);
  assert.equal(existsSync(join(dir,'capture-diagnostic.enc')),false);
  put('nixcache-proxy.private','retry: src/proxy.rs:12');
  const result = run();
  assert.equal(result.status,0,result.stderr);
  assert.doesNotMatch(result.stdout+result.stderr,/proxy\.rs/);
  assert.equal(read('capture-diagnostic.enc'),'retry: src/proxy.rs:12');
  assert.equal(existsSync(join(dir,'nixcache-proxy.private')),false);
});
