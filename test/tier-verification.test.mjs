import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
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
  put('nixcache',`#!/usr/bin/env bash
set -eu
if [[ "$1" == stage ]]; then exit 0; fi
[[ "$1" == snapshot && "$*" == *"--round 2"* ]]
case "$2" in
  download) [[ -z "\${MISSING:-}" ]] || exit 2; echo ciphertext > "$RUNNER_TEMP/snapshot.enc";;
  verify)
    [[ "$*" == *"--receipt-attempts $RECEIPT_ATTEMPTS"* ]]
    [[ "$*" == *"--summary $GITHUB_STEP_SUMMARY"* && "$*" == *"--repair-directory repair"* ]]
    [[ "$*" == *"--diagnostics verify-diagnostic.enc"* ]]
    echo "verified" >> "$GITHUB_STEP_SUMMARY"
    exit "\${STATUS:-0}"
    ;;
  *) exit 1;;
esac
`);
  const run = extra => execFileSync('bash',['actions/verify/download.sh'],{env:{...env,...extra},stdio:'pipe'});
  assert.throws(()=>run({MISSING:'1'}));
  assert.equal(existsSync(file('summary')),false);
  run();
  assert.equal(read('summary'),'verified\n');
  assert.throws(()=>run({STATUS:'1'}));
  const action = readFileSync('actions/verify/action.yml','utf8');
  assert.match(action, /nixcache-repair-attempt-.*github.run_attempt/);
  assert.match(action, /RECEIPT_ATTEMPTS: .*inputs.receipt-attempts/);
  assert.doesNotMatch(action,/BASELINE_TAG|session\.sh|nixcache-inputs|publication inspect/);
});
