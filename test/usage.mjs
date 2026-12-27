// 使用 Worker 与 D1 官方 Analytics 查询的响应结构。令牌和数据库名不能出现在公开输出。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { promisify } from 'node:util';
import { endpoint } from './metadata-fixture.mjs';

const execute = promisify(execFile);
const database = '01234567-89ab-cdef-0123-456789abcdef';
const token = 'test-analytics-only';
const account = 'a'.repeat(32);

async function usage(t,mode) {
  const root = await mkdtemp(join(tmpdir(),'usage-'));
  t.after(()=>rm(root,{force:true,recursive:true}));
  const service = await endpoint(t,async(req,res)=>{
    assert.equal(req.headers.authorization,'Bearer '+token);
    const send = value=>res.end(JSON.stringify(value));
    const zero = mode === 'zero';
    if (req.url.startsWith('/accounts/'+account+'/d1/database?')) {
      return send({success:true,result:[
        {uuid:database,name:'nixcache-metadata',file_size:zero?0:50_000_000},
        {uuid:'other',name:'private-db',file_size:zero?0:200_000_000},
      ],result_info:{total_count:2}});
    }
    assert.equal(req.url,'/graphql');
    let raw = '';
    for await (const chunk of req) raw+=chunk;
    const {query,variables} = JSON.parse(raw);
    assert.equal(variables.accountTag,account);
    const workers = query.includes('workersInvocationsAdaptive');
    const project = query.includes(workers?'scriptName:':'databaseId:');
    if (project) assert.ok(Object.values(variables).includes(workers?'nixcache-metadata':database));
    if (mode==='partial' && !project && workers) return send({errors:[{message:'private-db '+token}],data:null});
    const n = zero ? 0 : project?1:2;
    const data = workers ? {workersInvocationsAdaptive:[{sum:{requests:n*1000},quantiles:{cpuTimeP50:n*1250,cpuTimeP99:n*2500}}]} :
      {d1AnalyticsAdaptiveGroups:[{sum:{rowsRead:n*5000,rowsWritten:n*200}}]};
    send({data:{viewer:{accounts:[data]}},errors:null});
  });
  const output = join(root,'usage-report.json');
  const args = ['usage','--output',output,'--since',new Date(Date.now()-300000).toISOString()];
  const env = {...process.env,NIXCACHE_TEST_CF_PORT:new URL(service).port,
    CLOUDFLARE_ACCOUNT_ID:account,NIXCACHE_D1_ID:database,NIXCACHE_ANALYTICS_TOKEN:token};
  let result;
  if (mode === 'action') {
    const yaml = await readFile('actions/report/action.yml','utf8');
    const script = yaml.match(/case "\$KIND" in[\s\S]*?esac/)[0];
    await symlink(resolve(process.env.NIXCACHE_BIN),join(root,'nixcache'));
    await writeFile(join(root,'gh'),`#!/usr/bin/env bash
[[ -z "$NIXCACHE_ANALYTICS_TOKEN" && $1 == api && $2 == repos/org/project/actions/runs/7/attempts/2 && $4 == .run_started_at ]] || exit 1
echo '${args.at(-1)}'
`,{mode:0o700});
    Object.assign(env,{KIND:'usage',MEASURE_ROUND:'true',RUNNER_TEMP:root,GITHUB_REPOSITORY:'org/project',
      GITHUB_RUN_ID:'7',GITHUB_RUN_ATTEMPT:'2',PATH:root+':'+env.PATH});
    result = await execute('bash',['-eo','pipefail','-c',script],{env}).catch(e=>e);
  } else {
    result = await execute(process.env.NIXCACHE_BIN,args,{env}).catch(e=>e);
  }
  assert.equal(result.code??0,mode==='partial'?1:0,result.stderr);
  const report = await readFile(output,'utf8');
  for (const input of [database,token,account,'private-db','sha256:','/nix/store/']) {
    assert.ok(!(report+result.stdout+result.stderr).includes(input));
  }
  return JSON.parse(report).cloudflare;
}

test('Cloudflare 分开记录项目和账户、UTC 当日与整轮窗口的指标',async t=>{
  const {daily,round,complete} = await usage(t,'complete');
  assert.equal(complete,true);
  assert.equal(daily.project.requests,1000);
  assert.equal(daily.account.requests,2000);
  assert.equal(daily.account.requestsPercent,2);
  assert.equal(daily.project.rowsReadPercent,0.1);
  assert.equal(daily.account.rowsWrittenPercent,0.4);
  assert.equal(daily.project.storagePercent,10);
  assert.equal(daily.account.storagePercent,5);
  assert.equal(daily.project.cpuP50Ms,1.25);
  assert.equal(daily.account.cpuP99Ms,5);
  assert.equal(round.account.rowsRead,10000);
  assert.ok(round.durationMs >= 299000);
});

test('账户分析权限缺失仍保留项目和 D1 统计，账户请求量标未知',async t=>{
  const {daily,complete} = await usage(t,'partial');
  assert.equal(complete,false);
  assert.equal(daily.account.requests,null);
  assert.equal(daily.account.requestsPercent,null);
  assert.equal(daily.project.requests,1000);
  assert.equal(daily.account.rowsRead,10000);
  const {renderUsage} = await import('../actions/report/format.mjs');
  const summary = renderUsage({cloudflare:{daily,complete}});
  assert.match(summary,/账户.*未知/);
  assert.match(summary,/项目.*1000.*1\.00%/);
});

test('实测零请求的额度为零，CPU 分位数无样本，不能误报为 0 ms',async t=>{
  const cloudflare = await usage(t,'zero');
  const {renderUsage} = await import('../actions/report/format.mjs');
  assert.equal(cloudflare.complete,true);
  assert.equal(cloudflare.daily.project.cpuP99Ms,null);
  assert.equal(cloudflare.daily.account.requestsPercent,0);
  assert.equal(cloudflare.daily.project.storagePercent,0);
  assert.match(renderUsage({cloudflare}),/账户\|0 \(0\.00%\)\|无样本/);
});

test('本地 overview 按尝试保留采样区间和部分额度数据，导出不带账户名', async t=>{
  const dir = await mkdtemp(join(tmpdir(),'history-'));
  t.after(()=>rm(dir,{recursive:true,force:true}));
  const cloudflare = await usage(t,'partial');
  cloudflare.round.project.requests = token;
  cloudflare.round.project.unexpected = 7;
  const measuredAt = new Date().toISOString();
  const artifacts = [1,2].map(n=>({name:'nixcache-usage-report-attempt-'+n,created_at:measuredAt,expired:false,workflow_run:{id:37}}));
  await writeFile(join(dir,'gh'),`#!/usr/bin/env bash
if [[ $1 == api ]]; then
  echo '${JSON.stringify({artifacts})}'
else
  cp "$FIXTURE/usage-report.json" "\${!#}/usage-report.json"
fi
`,{mode:0o700});
  await writeFile(join(dir,'usage-report.json'),JSON.stringify({measuredAt,cloudflare:{...cloudflare,secret:token}}));
  const env = {...process.env,FIXTURE:dir,PATH:dir+':'+process.env.PATH};
  const {stdout} = await execute(process.env.NIXCACHE_BIN,['report','overview','--days','1','--json'],{env});
  const report = JSON.parse(stdout);
  assert.equal(report.usage.length,2);
  assert.equal(report.usage[0].round.project.rowsRead,5000);
  assert.equal(report.usage[0].round.project.requests,null);
  assert.equal(report.usage[0].round.project.unexpected,undefined);
  assert.equal(report.usage[1].daily.account.requests,null);
  assert.ok(!stdout.includes(token));
});

test('统计 Action 使用当前尝试的起点，查询 GitHub 时隔离分析凭据',async t=>{
  const {round,complete} = await usage(t,'action');
  assert.ok(complete && round.durationMs >= 299000);
});
