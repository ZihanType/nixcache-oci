import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, writeFileSync, readFileSync, rmSync } from 'node:fs';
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
    PUBLISH_JOB:'publish', METRICS:'true'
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
  "capture --path") cp "$RUNNER_TEMP/raw" "$NIXCACHE_OUTPUT_RECEIPT";;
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
  [['nixcache-plan','nixcache-publication'],'success','published'],
  [['nixcache-plan'],'failure','recover'],
  [[], 'skipped','commit'], [[], 'failure',''], [[], 'success',''], [[], null,'']
]) {
  test(`发布入口按原凭据选择操作 ${names} / ${prior} → ${operation || '拒绝'}`, t => {
    const {read,env} = runner(t,'promote');
    env.ARTIFACTS = JSON.stringify([{artifacts:names.map(name=>({name}))}]);
    env.JOBS = JSON.stringify([{jobs:prior?[{run_attempt:1,name:'publish',conclusion:prior,steps:[{}]}]:[]}]);
    const result = spawnSync('bash',['actions/promote/prepare.sh'],{env,encoding:'utf8'});
    assert.equal(result.status,operation ? 0 : 1,result.stderr);
    assert.equal(read('output'),operation ? 'operation='+operation+'\n' : '');
  });
}
