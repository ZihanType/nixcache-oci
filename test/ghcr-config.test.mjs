import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import test from 'node:test';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

function check(settings, flag='false') {
  return spawnSync('bash', ['actions/check-ghcr.sh', flag], {
    encoding: 'utf8', env: { PATH: process.env.PATH, CACHE_REPO: 'Owner/nix-cache',
      INPUTS_PRESENT:'true', ...settings },
  });
}

test('所有复合 Action 在第一步拒绝多余输入，检查下标与声明总数一致', () => {
  for (const item of readdirSync('actions', { withFileTypes: true }).filter(d => d.isDirectory())) {
    const yaml = readFileSync('actions/' + item.name + '/action.yml', 'utf8');
    const block = yaml.split(/^inputs:\s*$/m)[1]?.split(/^\S/m)[0] ?? '';
    const count = [...block.matchAll(/^  [\w-]+:/gm)].length;
    // Runner 会把未指定的声明也填入 inputs。先将通配结果转回数组，
    // 再将第一个越界值编码为 JSON，以区分 null 和空字符串。
    const first = yaml.split('  steps:\n')[1].split('\n    - ')[1];
    const expression = "toJSON(fromJSON(toJSON(inputs.*))[" + count + "]) != 'null'";
    assert.ok(first.includes(expression), item.name);
    assert.match(first, /exit 1/, item.name);
    assert.doesNotMatch(yaml, /default: .*github\.(token|repository)|env\.NIXCACHE_/);
    if (item.name !== 'install') {
      assert.match(yaml,/INPUTS_PRESENT: .*inputs\.repo != ''/,item.name);
      if (item.name !== 'capture') assert.match(yaml, /inputs\.github-token != ''/, item.name);
      assert.match(yaml.split('install.sh')[0], /id: config\n[\s\S]*check-ghcr\.sh/, item.name);
      // 校验前就失败时不能读取本次任务中其他步骤留下的报告和诊断。
      for (const condition of yaml.match(/if: (?:always|failure)\(\).*/g) ?? []) {
        assert.match(condition, /&& steps\.config\.outcome == 'success'/, item.name);
      }
    }
  }
});

test('只校验显式目标和操作参数，工作流环境不能改变调用结果', () => {
  for (const settings of [{},{NIXCACHE_REGISTRY:'other.example', NIXCACHE_REGISTRY_KIND:'',
    NIXCACHE_GC_POLICY:'all', NIXCACHE_TARGET_TAG:'other'}]) assert.equal(check(settings).status, 0);
  for (const settings of [
    {INPUTS_PRESENT:'false'}, {CACHE_REPO:'owner/repo/nix-cache'}, {CACHE_REPO:'team/..'}, {CACHE_REPO:'team/'},
  ]) assert.equal(check(settings).status, 1);
  assert.equal(check({},'typo').status,1);
});

function runner(t, action, step) {
  const dir=mkdtempSync(join(tmpdir(),'cache step-'));
  t.after(()=>rmSync(dir,{recursive:true,force:true}));
  const yaml=readFileSync('actions/'+action+'/action.yml','utf8');
  const command=yaml.split('    - name: '+step+'\n')[1].split('\n    - name:')[0].split('      run: |\n')[1];
  const file=join(dir,'calls');
  writeFileSync(join(dir,'nixcache'),`#!/usr/bin/env bash
set -eu
[[ -z "\${CACHE_TOKEN-}\${ARTIFACT_KEY-}\${GITHUB_TOKEN-}" ]]
[[ "$*" != *fixture-secret* ]]
if [[ "$1" == artifact ]]; then
  [[ "$*" == *'--artifact-key-file /dev/fd/7'* && "$(cat /dev/fd/7)" == fixture-secret-key ]]
  exit 0
fi
if [[ $1 == gc ]]; then
  [[ "$*" == *'--artifact-key-file /dev/fd/7'* && "$(cat /dev/fd/7)" == fixture-secret-key ]]
  [[ "$*" == *'--diagnostic-key-file /dev/fd/9'* && "$(cat /dev/fd/9)" == fixture-secret-key ]]
fi
[[ "$*" == *'--github-token-file /dev/fd/8'* && "$(cat /dev/fd/8)" == fixture-secret-token ]]
printf '%s\\n' "$*" >> "$RUNNER_TEMP/calls"
`,{mode:0o700});
  const env={PATH:dir+':'+process.env.PATH, GITHUB_ACTION_PATH:resolve('actions',action),
    GITHUB_OUTPUT:join(dir,'output'),GITHUB_STEP_SUMMARY:join(dir,'summary'),
    RUNNER_TEMP:dir,GITHUB_REPOSITORY:'owner/ci',GITHUB_RUN_ID:'5',GITHUB_RUN_ATTEMPT:'3',
    CACHE_REPO:'owner/cache', CACHE_TOKEN:'fixture-secret-token', ARTIFACT_KEY:'fixture-secret-key',
    PUBLIC_KEY:'pub', METRICS:'false', NIXCACHE_REPO:'other/cache', NIXCACHE_DRY_RUN:'true',
    NIXCACHE_MAX_DELETIONS:'5000', NIXCACHE_CHECK_PERMISSIONS:'true', NIXCACHE_PUBLIC_KEY:'other',
    GITHUB_TOKEN:'unexpected', NIXCACHE_UPLOAD_JOURNAL:'/unused', NIXCACHE_GC_POLICY:'invalid'};
  return options=>{
    writeFileSync(file,'');
    const result=spawnSync('bash',['-e','-c',command],{env:{...env,...options},encoding:'utf8'});
    assert.doesNotMatch(result.stdout+result.stderr,/fixture-secret/);
    return {...result,calls:readFileSync(file,'utf8')};
  };
}

test('独立初始化只调用 init，按需保存每次尝试的计量', t => {
  const action=readFileSync('actions/init/action.yml','utf8');
  assert.doesNotMatch(action,/signing-key|nixcache capture|install-nix-action/);
  assert.match(action,/if: always\(\).*inputs.metrics[\s\S]*nixcache-upload-prepare-attempt-.*github.run_attempt[\s\S]*path: .*\/nixcache-init\.jsonl/);
  const run=runner(t,'init','初始化缓存包');
  for(const metrics of ['true','false']) {
    const result=run({METRICS:metrics,PUBLIC_KEY:''});
    assert.equal(result.status,0,result.stderr);
    assert.match(result.calls,/^init --repo owner\/cache --run-repository owner\/ci /);
    assert.equal(result.calls.includes('--upload-journal'),metrics==='true');
    assert.doesNotMatch(result.calls,/--public-key/);
  }
  assert.match(run({}).calls,/--public-key pub/);
  assert.notEqual(run({CACHE_TOKEN:''}).status,0);
});

test('GC 仅对明确的预览和执行使用指定上限和两种保留天数', t => {
  const run=runner(t,'gc','执行指定的回收操作');
  const limits={PATH_DAYS:'1',SNAPSHOT_DAYS:'7',MAX_DELETIONS:'100'};
  for(const MODE of ['dry-run','apply']) {
    const measured=run({MODE,...limits,METRICS:'true'});
    assert.equal(measured.status,0,measured.stderr);
    assert.match(measured.calls,/--upload-journal .*nixcache-uploads\/gc.jsonl/);
    const result=run({MODE,...limits});
    assert.equal(result.status,0,result.stderr);
    assert.match(result.calls,/^gc --repo owner\/cache --run-repository owner\/ci /);
    assert.ok(result.calls.includes('--mode '+MODE+' --public-key pub --max-deletions 100 --retention-days 1 --snapshot-retention-days 7 '));
    assert.match(result.calls,/--sealed-report .*gc-report.enc --github-output .*output --summary .*summary/);
  }
  for(const missing of ['CACHE_TOKEN','ARTIFACT_KEY','CACHE_REPO']) {
    const invalid=run({MODE:'apply',...limits,[missing]:''});
    assert.notEqual(invalid.status,0,missing);
    assert.equal(invalid.calls,'');
  }
  // 输入原样交给 Rust，缺项、冲突和非正整数由同一个参数解析器拒绝。
  assert.match(run({MODE:'apply',...limits,MAX_DELETIONS:'bad'}).calls,/--max-deletions bad /);
  assert.match(run({MODE:'check-permissions',...limits}).calls,/--retention-days 1 /);
  const probe=run({MODE:'check-permissions',PATH_DAYS:'',SNAPSHOT_DAYS:'',MAX_DELETIONS:'',PUBLIC_KEY:''});
  assert.equal(probe.status,0,probe.stderr);
  assert.match(probe.calls,/--mode check-permissions /);
  assert.doesNotMatch(probe.calls,/--public-key|--max-deletions|retention-days|--sealed-report/);
});

test('手动查询与存储盘点只使用 GHCR 只读身份', () => {
  const yaml=readFileSync('.github/workflows/list-cache.yml','utf8');
  assert.match(yaml,/packages: read/);
  assert.match(yaml,/repo:\n +description: [^\n]+\n +required: true/);
  assert.match(yaml,/CACHE_REPO: .*inputs.repo/);
  assert.match(yaml,/CACHE_TOKEN: .*github.token/);
  assert.doesNotMatch(yaml,/id-token/);
  const report=readFileSync('actions/report/action.yml','utf8');
  assert.match(report,/publication_command inventory/);
  assert.match(report,/args=\("\$\{context\[@\]\}" --public-key "\$PUBLIC_KEY"/);
});

test('手动查询将筛选表达式按单个参数原样传递', () => {
  const yaml=readFileSync('.github/workflows/list-cache.yml','utf8');
  const script=yaml.split('      - name: Execute Query\n')[1].split('        run: |\n')[1];
  assert.doesNotMatch(script,/\$\{\{/);
  const patterns='*linux* "$HOME" $(echo abc)';
  const result=spawnSync('bash',['-eu','-c','nixcache() { printf "%s\\n" "$@"; }\n'+script],{
    encoding:'utf8',
    env:{MODE:'filter',PATTERNS:patterns,SYSTEM:'all',LIMIT:'50',PUBLIC_KEY:'test',CACHE_REPO:'owner/cache',CACHE_TOKEN:'fixture'},
  });
  assert.equal(result.status,0,result.stderr);
  assert.deepEqual(result.stdout.trim().split('\n'),[
    'list','--repo','owner/cache','--public-key','test','--limit','50','--format','summary','--patterns',patterns,
    '--github-token-file','/dev/fd/8',
  ]);
});
