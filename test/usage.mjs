// 使用 Worker 与 D1 官方 Analytics 查询的响应结构。令牌和数据库名不能出现在公开输出。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { promisify } from 'node:util';
import { renderUsage } from '../actions/report/format.mjs';
import { endpoint } from './metadata-fixture.mjs';

const execute = promisify(execFile);
const database = '01234567-89ab-cdef-0123-456789abcdef';
const other = '76543210-89ab-cdef-0123-456789abcdef';
const token = 'test-analytics-only';
const account = 'a'.repeat(32);
const before = (end,minutes)=>new Date(Date.parse(end)-minutes*60_000).toISOString().replace('.000Z','Z');

async function usage(t,mode,storageResponse) {
  const root = await mkdtemp(join(tmpdir(),'usage-'));
  t.after(()=>rm(root,{force:true,recursive:true}));
  const unexpected = [];
  const service = await endpoint(t,async(req,res)=>{
    assert.equal(req.headers.authorization,'Bearer '+token);
    const send = value=>res.end(JSON.stringify(value));
    const zero = mode === 'zero';
    if (req.url !== '/graphql') {
      unexpected.push(req.url);
      return res.writeHead(403).end();
    }
    let raw = '';
    for await (const chunk of req) raw+=chunk;
    const {query,variables} = JSON.parse(raw);
    assert.equal(variables.accountTag,account);
    if (query.includes('d1StorageAdaptiveGroups')) {
      const {start,end} = variables;
      assert.equal(start,before(end,24*60));
      assert.match(query,/dimensions\s*\{\s*databaseId\s+datetime\s*\}/);
      assert.match(query,/max\s*\{\s*databaseSizeBytes\s*\}/);
      const row = (databaseId,minutes,databaseSizeBytes)=>({
        dimensions:{databaseId,datetime:before(end,minutes)},max:{databaseSizeBytes}
      });
      // 顺序打乱，项目缩容后有重复样本。另一个库只在窗口起点留下记录。
      const samples = [row(database,10,zero?0:50_000_000),row(other,24*60,zero?0:200_000_000),
        row(database,25,90_000_000),row(database,10,zero?0:50_000_000)];
      if (storageResponse) {
        const {rows,errors} = storageResponse(row,query);
        return send({data:{viewer:{accounts:[{d1StorageAdaptiveGroups:rows}]}},errors});
      }
      return send({data:{viewer:{accounts:[{d1StorageAdaptiveGroups:samples}]}},errors:null});
    }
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
  const args = ['usage','--output',output];
  if (mode !== 'storage') args.push('--since',new Date(Date.now()-300000).toISOString());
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
  assert.deepEqual(unexpected,[],'分析只读令牌只用于 GraphQL');
  assert.equal(result.code??0,mode==='partial'||storageResponse?1:0,result.stderr);
  const report = await readFile(output,'utf8');
  for (const input of [database,other,token,account,'private-db','sha256:','/nix/store/']) {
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
  assert.deepEqual(daily.project.storageSample,{bytes:50_000_000,percent:10,databases:1,
    earliest:before(daily.end,10),latest:before(daily.end,10)});
  assert.deepEqual(daily.account.storageSample,{bytes:250_000_000,percent:5,databases:2,
    earliest:before(daily.end,24*60),latest:before(daily.end,10)});
  assert.equal(round.account.storageSample,null);
  assert.equal(daily.project.cpuP50Ms,1.25);
  assert.equal(daily.account.cpuP99Ms,5);
  assert.equal(round.account.rowsRead,10000);
  assert.ok(round.durationMs >= 299000);
});

test('独立统计未传构建窗口时，分析只读令牌取得可核实的样本即可成功',async t=>{
  const {daily,round,complete} = await usage(t,'storage');
  assert.equal(round,null);
  assert.equal(complete,true);
  assert.equal(daily.account.storageSample.databases,2);
  assert.equal(daily.project.storageSample.bytes,50_000_000);
});

test('账户分析权限缺失仍保留项目和 D1 统计，账户请求量标未知',async t=>{
  const {daily,complete} = await usage(t,'partial');
  assert.equal(complete,false);
  assert.equal(daily.account.requests,null);
  assert.equal(daily.account.requestsPercent,null);
  assert.equal(daily.project.requests,1000);
  assert.equal(daily.account.rowsRead,10000);
  const summary = renderUsage({cloudflare:{daily,complete}});
  assert.match(summary,/账户.*未知/);
  assert.match(summary,/项目.*1000.*1\.00%/);
});

test('存储样本不可核实时两项占用均未知，独立统计失败并保留其他指标',async t=>{
  const samples = {
    '同库同刻冲突':row=>({rows:[row(database,2,3),row(database,1,2),row(database,2,4)]}),
    '缺库标识':row=>({rows:[row(database,1,1),row('',2,3)]}),
    '晚于窗口或等于截止时刻':row=>({rows:[row(database,0,5)]}),
    '早于窗口':row=>({rows:[row(database,24*60+1,5)]}),
    '整页可能截断':(row,query)=>{
      const limit = Number(query.match(/limit:\s*(\d+)/)[1]);
      return {rows:Array.from({length:limit},(_,i)=>row(database,(i+1)/60,5))};
    },
    '最新值为空，不能回退到旧样本':row=>({rows:[row(database,2,2),row(database,1,null)]}),
    '缺项目':row=>({rows:[row(other,2,7)]}),
    '无样本':()=>({rows:[]}),
    '存储查询错误':row=>({rows:[row(database,2,3)],errors:[{message:token}]}),
  };
  for (const [name,response] of Object.entries(samples)) {
    await t.test(name,async t=>{
      const {daily,complete} = await usage(t,'storage',response);
      assert.equal(complete,false);
      assert.equal(daily.complete,false);
      assert.equal(daily.account.storageSample,null);
      assert.equal(daily.project.storageSample,null);
      assert.equal(daily.project.rowsRead,5000);
      assert.equal(daily.account.requests,2000);
      assert.match(renderUsage({cloudflare:{daily,complete}}),/D1 存储样本[\s\S]*账户\|未知[\s\S]*项目\|未知/);
    });
  }
});

test('实测零请求的额度为零，CPU 分位数无样本，不能误报为 0 ms',async t=>{
  const cloudflare = await usage(t,'zero');
  assert.equal(cloudflare.complete,true);
  assert.equal(cloudflare.daily.project.cpuP99Ms,null);
  assert.equal(cloudflare.daily.account.requestsPercent,0);
  assert.equal(cloudflare.daily.project.storageSample.percent,0);
  assert.match(renderUsage({cloudflare}),/账户\|0 \(0\.00%\)\|无样本/);
  assert.match(renderUsage({cloudflare}),/D1 存储样本[\s\S]*项目\|0 B \(0\.00%\)\|1\|/);
});

test('本地 overview 按尝试保留采样区间和部分额度数据，导出不带账户名', async t=>{
  const dir = await mkdtemp(join(tmpdir(),'history-'));
  t.after(()=>rm(dir,{recursive:true,force:true}));
  const cloudflare = await usage(t,'partial');
  cloudflare.round.project.requests = token;
  cloudflare.round.project.unexpected = 7;
  cloudflare.daily.project.storageSample.earliest = token;
  cloudflare.daily.account.storageSample.databaseId = token;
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
  assert.equal(report.usage[1].daily.project.storageSample,null);
  assert.equal(report.usage[1].daily.account.storageSample.databases,2);
  assert.equal(report.usage[1].daily.account.storageSample.latest,before(cloudflare.daily.end,10));
  assert.ok(!stdout.includes(token));
});

test('统计 Action 使用当前尝试的起点，查询 GitHub 时隔离分析凭据',async t=>{
  const cloudflare = await usage(t,'action');
  const {round,complete,daily} = cloudflare;
  assert.ok(complete && round.durationMs >= 299000);
  const summary = renderUsage({cloudflare});
  assert.match(summary,/D1 存储样本.*24 小时/);
  assert.ok(summary.includes('|账户|250000000 B (5.00%)|2|'+before(daily.end,24*60)+' 至 '+before(daily.end,10)+'|'));
  assert.ok(summary.includes('|项目|50000000 B (10.00%)|1|'+before(daily.end,10)+'|'));
  assert.match(summary,/实时.*未知/);
  assert.doesNotMatch(summary,/当前 D1 占用/);
  daily.account.storageSample = {...daily.account.storageSample,bytes:12288,percent:0.00024576};
  assert.match(renderUsage({cloudflare}),/12288 B \(<0\.01%\)/);
});
