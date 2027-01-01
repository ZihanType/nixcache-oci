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
    EXPECT_SYSTEMS:'x86_64-linux', OBSERVE:'true', PREWARM:'false',
    CACHE_REPO:'owner/cache', CACHE_TOKEN:'fixture-token', ARTIFACT_KEY:'fixture-key', PUBLIC_KEY:'fixture-public',
    NIXCACHE_REPO:'other/cache', NIXCACHE_EXPECT_SYSTEMS:'other-system', NIXCACHE_OBSERVE:'false',
    PUBLISH_JOB:'统一发布', ROUND:'2', INPUT_ATTEMPT:'1', LEVEL:'full', SNAPSHOT_TTL_HOURS:'6',
    GITHUB_STEP_SUMMARY:join(dir,'summary'), METRICS:'true',RECEIPT_ATTEMPTS:'{"x86_64-linux":2}'
  };
  put('output','');
  put('nixcache',`#!/usr/bin/env bash
set -eu
[[ "$*" != *"fixture-key"* && "$*" != *"fixture-token"* && -z "\${CACHE_TOKEN-}\${ARTIFACT_KEY-}" ]]
if [[ "$1" == proxy-session ]]; then
  [[ "$*" == *"--directory $RUNNER_TEMP"* && "$*" == *"ready --build-targets $BUILD_TARGETS"* ]]
  echo '缓存代理在就绪前退出' >&2
  exit 1
fi
if [[ "$1" == stage ]]; then
  [[ "$*" == *"--run-repository owner/test"* && "$*" == *"--run-id 101"* && "$*" == *"--run-attempt $GITHUB_RUN_ATTEMPT"* ]]
  printf '%s\\n' "$*" >> "$RUNNER_TEMP/stages"
  exit 0
fi
if [[ "$1" == capture || "$1" == artifact || "$1" == snapshot || "$1" == publication ]]; then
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
  "artifact gather")
    shift 2
    tmp="$RUNNER_TEMP/test.gather"
    : > "$tmp"
    while (( $# )); do
      case "$1" in
        --output) out=$2;;
        --stage) stage=$2;;
        --session-outcome) [[ "$2" == failure ]];;
        --github-output) output=$2;;
        --trace|--failed-log) if [[ -s "$2" ]]; then cat "$2" >> "$tmp"; fi;;
        --build-session) if [[ -f "$2/capture-failure.json" ]]; then jq -c '{captureFailure:.}' "$2/capture-failure.json" >> "$tmp"; fi;;
        --proxy-directory) for f in "$2/nixcache-proxy.private" "$2/nixcache-proxy.log"; do
          if [[ -s "$f" ]]; then cat "$f" >> "$tmp"; rm "$f"; fi
        done;;
        --failed) shift; continue;;
      esac
      shift 2
    done
    if [[ -s "$tmp" ]]; then
      mv "$tmp" "$out"
      echo "diagnostic=$out" >> "$output"
    fi;;
  "artifact check-key") ;;
  "capture --build-session")
    [[ "$*" == *"--delivery-directory $RUNNER_TEMP"* && "$*" == *"--diagnostic-log"* ]]
    [[ "$*" == *"--github-output $GITHUB_OUTPUT"* && "$*" == *"--summary $RUNNER_TEMP/summary"* ]]
    [[ "$*" == *"--system x86_64-linux"* && "$*" == *"--input-id-file $INPUT_ID_FILE"* ]]
    [[ "$*" != *"--output-receipt"* && "$(cat /dev/fd/9)" == fixture-key ]]
    [[ "$*" == *"--sealed-diagnostic-output $RUNNER_TEMP/capture-diagnostic.enc"* ]]
    echo 'hidden external output' >&2
    if [[ "$OUTCOME" == failure ]]; then exit 1; fi
    if [[ "$OUTCOME" != empty ]]; then
      echo encrypted > "$RUNNER_TEMP/receipt-$SYSTEM.enc"
      if [[ "$*" == *"--observe"* ]]; then echo encrypted > "$RUNNER_TEMP/sample-$SYSTEM.enc"; fi
    fi
    echo "result=$OUTCOME" >> "$GITHUB_OUTPUT";;
  "publication-inputs --round")
    [[ "$*" == *"--input-attempt 1"* && "$*" == *"--publish-job 统一发布"* ]]
    [[ "$(cat /dev/fd/7)" == fixture-key && "$(cat /dev/fd/8)" == fixture-token ]]
    case "\${OPERATION:-commit}" in
      published) echo private > snapshot.enc;;
      recover) echo private > plan.enc;;
      commit) echo input > input-id; mkdir receipts; echo '{}' > receipts/receipt-x86_64-linux.enc;;
    esac
    echo "operation=\${OPERATION:-commit}" >> "$GITHUB_OUTPUT";;
  "publication prepare")
    [[ "$*" == *"--round 2"* && "$*" == *"--level full --snapshot-ttl-hours 6"* ]]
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
    [[ "$*" == *"--github-output $GITHUB_OUTPUT"* && "$*" == *"--summary $GITHUB_STEP_SUMMARY"* ]]
    printf '%s\\n' 'systems=x86_64-linux' 'attempts={"x86_64-linux":2}' 'failed=true' >> "$GITHUB_OUTPUT"
    echo '统一发布' >> "$GITHUB_STEP_SUMMARY"
    [[ "$*" == *"--receipt-attempts $RECEIPT_ATTEMPTS"* && "$*" == *"--github-output $GITHUB_OUTPUT"* && "$*" == *"--summary $GITHUB_STEP_SUMMARY"* ]]
    printf '%s\\n' level=full 'attempts={"x86_64-linux":2}' systems=x86_64-linux round=2 failed=true complete=false frozen-at=1796054400 >> "$GITHUB_OUTPUT"
    echo '已提交平台数为 1。' >> "$GITHUB_STEP_SUMMARY";;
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
  Object.assign(env,{OPERATION:'ready', SESSION_OUTCOME:'failure', SYSTEM:'aarch64-darwin', PORT:'37515',
    BUILD_TARGETS:join(dir,'targets'), OBSERVE:'false'});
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
  Object.assign(env,{OPERATION:'preload',SESSION_OUTCOME:'failure',SYSTEM:'aarch64-darwin'});
  put('nixcache-proxy.log','private-error');
  put('proxy-diagnostic.enc','stale');
  put('nixcache', '#!/usr/bin/env bash\necho partial > "$RUNNER_TEMP/partial"\necho private-failure >&2\nexit 1\n');
  const result=spawnSync('bash',['actions/proxy/diagnostic.sh'],{env,encoding:'utf8'});
  assert.equal(result.status,1);
  assert.match(readFileSync('actions/proxy/action.yml','utf8'), /steps\.seal\.outcome == 'failure'[^]*::warning::代理诊断交付失败/);
  assert.doesNotMatch(result.stdout+result.stderr,/private-|fixture-key/);
  assert.equal(read('output'),'');
  assert.equal(read('proxy-diagnostic.enc'),'stale');
});

test('收尾按各自原尝试取附件，丢失平台不阻止有效回执传给验收', t => {
  const {read,put,env} = runner(t,'finish');
  env.ROUND = '2';
  env.RECEIPT_ATTEMPTS = '{"x86_64-linux":2,"aarch64-darwin":1}';
  env.EXPECT_SYSTEMS = 'x86_64-linux,aarch64-darwin';
  const ready=spawnSync('bash',['actions/finish/prepare.sh'],{env,encoding:'utf8'});
  assert.equal(ready.status,0,ready.stderr);
  assert.match(read('output'),/^operation=commit$/m);
  const plan=spawnSync('bash',['actions/finish/new-plan.sh'],{env,encoding:'utf8'});
  assert.equal(plan.status,0,plan.stderr);
  assert.equal(read('plan.enc').trim(),'private');
  env.OPERATION='commit';
  const result=spawnSync('bash',['actions/finish/finish.sh'],{env,encoding:'utf8'});
  assert.equal(result.status,0,result.stderr);
  assert.match(read('stages'),/renewal start.*\n.*renewal end 0.*\n.*freeze start.*\n.*freeze end 0/);
  assert.match(read('output'),/^systems=x86_64-linux$/m);
  assert.match(read('output'),/^attempts=\{"x86_64-linux":2\}$/m);
  assert.match(read('output'),/^failed=true$/m);
  assert.doesNotMatch(read('output')+read('summary')+result.stdout+result.stderr,/private|\/nix\/store\/|sha256:/);
  const action=readFileSync('actions/finish/action.yml','utf8');
  assert.match(action,/name: nixcache-plan-attempt-.*\n +path: .*plan\.enc\n +retention-days: 2[\s\S]*steps\.save-plan\.outcome == 'success'[\s\S]+finish\.sh[\s\S]+name: nixcache-snapshot-attempt-.*\n +path: .*snapshot\.enc\n +retention-days: 2/);
  assert.doesNotMatch(action,/overwrite:/);
});

for (const outcome of ['complete','partial','empty','failure']) {
  test('转交密文及捕获状态，退出时清理会话明文 '+outcome, t => {
    const {dir,read,put,env}=runner(t,'capture');
    put('input-id','test');
    put('receipt.json','private-original');
    Object.assign(env,{SYSTEM:'x86_64-linux',BUILD_SESSION:dir,INPUT_ID_FILE:join(dir,'input-id'),
      BUILD_JSON:join(dir,'build.json'), OUTCOME:outcome, OBSERVE:String(outcome==='complete')});
    const script=readFileSync('actions/capture/action.yml','utf8').split('    - name: 捕获并上传签名产物')[1]
      .split('      run: |\n')[1].split('\n    - name:')[0].replace(/^        /gm,'');
    put('capture.sh',script);
    const result=spawnSync('bash',[join(dir,'capture.sh')],{env,encoding:'utf8'});
    assert.equal(result.status,outcome==='failure'?1:0,result.stderr);
    assert.equal(existsSync(join(dir,'receipt.json')),false);
    assert.equal(read('output'),outcome==='failure'?'':'result='+outcome+'\n');
    assert.equal(existsSync(join(dir,'receipt-x86_64-linux.enc')),['complete','partial'].includes(outcome));
    assert.equal(existsSync(join(dir,'sample-x86_64-linux.enc')),outcome==='complete');
    assert.doesNotMatch(result.stdout+result.stderr,/private-original|fixture-key|hidden external output/);
  });
}

test('只读重试优先使用原始发布记录，记录缺失只能从原计划查证，禁止下载旧回执重发', t => {
  for (const op of ['published','recover']) {
    const {env,put,read} = runner(t,'finish');
    Object.assign(env,{GITHUB_RUN_ATTEMPT:'3',OPERATION:op});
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

test('观测先交付、后展示，显示失败独立告警，发布凭证独立上传', () => {
  const report = readFileSync('actions/report/action.yml','utf8');
  const finish = readFileSync('actions/finish/action.yml','utf8');
  assert.match(report,/report observe[\s\S]+nixcache-observation-attempt-[\s\S]+steps\.save-observation\.outcome == 'success'[\s\S]+report render[\s\S]+复用摘要展示失败/);
  assert.doesNotMatch(report,/EXPECT_SYSTEMS|observe\.mjs|reuse\.sh/);
  assert.match(finish,/steps\.finish\.outcome == 'success'[\s\S]+report publication[\s\S]+nixcache-publication-attempt-[\s\S]+inputs\.publication-retention-days/);
});
