// 使用 Worker 与 D1 官方 Analytics 查询的响应结构。令牌和数据库名不能出现在公开输出。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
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

async function usage(t,mode,storageResponse,options) {
  const seen = new Set();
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
    if ((mode==='partial'||mode==='action-error') && !project && workers) return send({errors:[{message:'private-db '+token}],data:null});
    const id = JSON.stringify([variables.start,variables.end,workers,project]);
    if (mode==='delayed' && !seen.has(id)) {
      seen.add(id);
      return send({data:{viewer:{accounts:[{}]}},errors:null});
    }
    const n = zero ? 0 : project?1:2;
    const average = {sampleInterval:mode==='sampled' ? 4 : 1};
    if (mode==='billing-limit') {
      const point = workers ? {workersInvocationsAdaptive:[{avg:average,sum:{requests:n*50_000},
        quantiles:{cpuTimeP50:1250,cpuTimeP99:2500}}]} :
        {d1AnalyticsAdaptiveGroups:[{avg:average,sum:{readQueries:n*49_994,writeQueries:n*6,
          rowsRead:n*2_500_000,rowsWritten:n*50_000}}]};
      return send({data:{viewer:{accounts:[point]}},errors:null});
    }
    const data = workers ? {workersInvocationsAdaptive:[{avg:average,sum:{requests:mode==='billing'&&project?7:n*1000},quantiles:{cpuTimeP50:n*1250,cpuTimeP99:n*2500}}]} :
      {d1AnalyticsAdaptiveGroups:[{avg:average,sum:{readQueries:n*17,writeQueries:n*6,rowsRead:n*5000,rowsWritten:n*200}}]};
    send({data:{viewer:{accounts:[data]}},errors:null});
  });
  const output = join(root,'usage-report.json');
  const args = ['usage','--output',output];
  if (options) args.push(...options);
  else if (mode !== 'storage') args.push('--since',new Date(Date.now()-300000).toISOString());
  const env = {...process.env,NIXCACHE_TEST_CF_PORT:new URL(service).port,
    CLOUDFLARE_ACCOUNT_ID:account,NIXCACHE_D1_ID:database,NIXCACHE_ANALYTICS_TOKEN:token};
  if (mode.startsWith('billing')) {
    const row={BillingAccountId:account,ChargeCategory:'Usage',ChargePeriodStart:'2026-03-03T00:00:00Z',
      ChargePeriodEnd:'2026-03-04T00:00:00Z',x_BillableMetricId:'test-observability-ingestion',ConsumedQuantity:0.25,
      ConsumedUnit:'GB',PricingQuantity:0,BillingAccountName:'private-db'};
    const rows=[row,{...row,x_BillableMetricId:'other-service',ConsumedQuantity:1}];
    if (mode==='billing-month') row.ChargePeriodStart='2026-03-01T00:00:00Z';
    if (mode==='billing-account') row.BillingAccountId='b'.repeat(32);
    if (mode==='billing-events') row.ConsumedUnit='events';
    if (mode==='billing-duplicate') rows.push(row);
    if (mode==='billing-incomplete') delete row.ConsumedQuantity;
    if (mode==='billing-over') row.ConsumedQuantity=0.26;
    await writeFile(join(root,'cf'),`#!/usr/bin/env bash
[[ -z "$NIXCACHE_ANALYTICS_TOKEN" && $CLOUDFLARE_API_TOKEN == billing-only && "$*" == 'billing usage get-account-usage-v2 --from 2026-03-03 --to 2026-03-04' ]] || exit 1
echo '${JSON.stringify(rows)}'
`,{mode:0o700});
    Object.assign(env,{PATH:root+':'+env.PATH,HOME:root,NIXCACHE_BILLING_TOKEN:'billing-only',
      NIXCACHE_INGESTION_METRIC:'test-observability-ingestion'});
  }
  let result;
  if (mode.startsWith('action')) {
    const yaml = await readFile('actions/report/action.yml','utf8');
    const script = yaml.match(/case "\$KIND" in[\s\S]*?esac/)[0];
    await symlink(resolve(process.env.NIXCACHE_BIN),join(root,'nixcache'));
    const at=Date.now()-420000;
    await writeFile(join(root,'gh'),`#!/usr/bin/env bash
[[ -z "$NIXCACHE_ANALYTICS_TOKEN" && -z "$NIXCACHE_D1_ID" ]] || exit 1
if [[ $1 == run && $2 == download ]]; then
  mkdir -p "\${!#}"
  echo '{"target":"production","runId":7,"attempt":1,"stage":"verify","rows":[{"day":"${new Date(at).toISOString().slice(0,10)}","firstAt":${at},"lastAt":${at},"requests":1,"queries":4,"rowsRead":2,"rowsWritten":0,"failed":0,"missing":0,"retry":false,"group":"verify"}]}' > "\${!#}/cost-verify.json"
  exit
fi
[[ $1 == api && $2 == repos/org/project/actions/runs/7/attempts/* && $4 == .run_started_at ]] || exit 1
if [[ $2 == */1 ]]; then echo '${before(new Date(),10)}'; else echo '${args.at(-1)}'; fi
`,{mode:0o700});
    Object.assign(env,{KIND:'usage',MEASURE_ROUND:'true',RUNNER_TEMP:root,GITHUB_ACTION_PATH:resolve('actions/report'),GITHUB_REPOSITORY:'org/project',
      GITHUB_RUN_ID:'7',GITHUB_RUN_ATTEMPT:'2',PATH:root+':'+env.PATH});
    result = await execute('bash',['-eo','pipefail','-c',script],{env}).catch(e=>e);
  } else {
    result = await execute(process.env.NIXCACHE_BIN,args,{env}).catch(e=>e);
  }
  assert.deepEqual(unexpected,[],'分析只读令牌只用于 GraphQL');
  const missingBilling = mode.startsWith('billing-') && !['billing-over','billing-limit'].includes(mode);
  assert.equal(result.code??0,mode==='partial'||storageResponse||missingBilling?1:0,result.stderr);
  if (mode==='action-error') assert.match(result.stdout,/::warning::/);
  const report = await readFile(output,'utf8');
  for (const input of [database,other,token,account,'private-db','billing-only','test-observability-ingestion','sha256:','/nix/store/']) {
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
  cloudflare.run=structuredClone(cloudflare.round);
  cloudflare.run.project.raw=token;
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
  assert.equal(report.usage[0].fullRun.project.queries,23);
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
  assert.ok(cloudflare.run.durationMs >= 599000);
  assert.equal(cloudflare.reconciliation.project.queries.expected,4);
  assert.equal(cloudflare.reconciliation.unattributed.rowsRead,4998);
  assert.equal(cloudflare.reconciliation.verdict,'informational');
  const summary = renderUsage({cloudflare});
  assert.match(summary,/D1 存储样本.*24 小时/);
  assert.ok(summary.includes('|账户|250000000 B (5.00%)|2|'+before(daily.end,24*60)+' 至 '+before(daily.end,10)+'|'));
  assert.ok(summary.includes('|项目|50000000 B (10.00%)|1|'+before(daily.end,10)+'|'));
  assert.match(summary,/实时.*未知/);
  assert.doesNotMatch(summary,/当前 D1 占用/);
  daily.account.storageSample = {...daily.account.storageSample,bytes:12288,percent:0.00024576};
  assert.match(renderUsage({cloudflare}),/12288 B \(<0\.01%\)/);
});

test('D1 分列读写查询，标注自适应采样和免费分母，不能凭 CPU 分位数保证合规',async t=>{
  const cloudflare = await usage(t,'sampled');
  const {daily,round} = cloudflare;
  assert.equal(daily.account.readQueries,34);
  assert.equal(round.project.writeQueries,6);
  assert.equal(round.project.queries,23);
  assert.equal(round.project.workerSampleInterval,4);
  assert.equal(daily.account.d1SampleInterval,4);
  const summary = renderUsage({cloudflare});
  assert.match(summary,/采样间隔/);
  assert.match(summary,/100000.*5000000.*100000/);
  assert.match(summary,/分位数.*不能.*每/);
});

test('固定跨日的重跑窗口，首次延迟缺数仍保存，复查同一窗口，整次运行独立计量',async t=>{
  const start='2026-03-03T23:35:20Z', attempt='2026-03-03T23:57:00Z';
  const midnight='2026-03-04T00:00:00Z', end='2026-03-04T00:07:00Z';
  const cloudflare = await usage(t,'delayed',null,['--run-since',start,'--since',attempt,'--until',end,
    '--run-id','42','--attempt','2','--target','benchmark','--recheck-after','1']);
  assert.equal(cloudflare.complete,true);
  const {initial,run,round,daily} = cloudflare;
  assert.equal(cloudflare.target,'benchmark');
  assert.deepEqual([cloudflare.runId,cloudflare.attempt],[42,2]);
  assert.equal(initial.complete,false);
  assert.equal(initial.round.account.requests,null);
  assert.equal(initial.round.start,round.start);
  assert.equal(initial.run.end,end);
  assert.ok(Date.parse(cloudflare.measuredAt)>Date.parse(initial.measuredAt));
  assert.deepEqual([daily.start,daily.end],[midnight,end]);
  assert.deepEqual([run.start,run.end,run.project.requests],[start,end,1000]);
  assert.deepEqual([round.start,round.end,round.project.requests],[attempt,end,1000]);
  assert.deepEqual(run.slices.map(w=>[w.start,w.end]),[[start,midnight],[midnight,end]]);
  assert.deepEqual(round.slices.map(w=>[w.start,w.end]),[[attempt,midnight],[midnight,end]]);
  const summary=renderUsage({cloudflare});
  assert.match(summary,/42.*2.*benchmark/);
  assert.match(summary,/首次.*复查/);
  assert.ok(summary.includes(midnight));
});

test('账户摄入只取同日已核实的账单总用量，不能取计费净额、事件数或月度聚合',async t=>{
  const args=['--until','2026-03-04T00:00:00Z'];
  const result=await usage(t,'billing',null,args);
  assert.equal(result.daily.account.ingestionBytes,250_000_000);
  assert.equal(result.daily.account.ingestionPercent,50);
  assert.equal(result.daily.project.ingestionBytes,null);
  assert.match(renderUsage({cloudflare:result}),/250000000 B.*50.00%.*250 MB/);
  const over=await usage(t,'billing-over',null,args);
  assert.match(renderUsage({cloudflare:over}),/超出/);
  for (const mode of ['month','account','events','duplicate','incomplete']) {
    const value=await usage(t,'billing-'+mode,null,args);
    assert.equal(value.complete,false,mode);
    assert.equal(value.daily.account.ingestionBytes,null);
    assert.equal(value.daily.account.requests,2000);
  }
});

test('隔离验收覆盖经过的完整 UTC 日，并继续单独记录实际运行截止点',async t=>{
  const start='2026-03-03T23:35:20Z', end='2026-03-04T00:07:00Z';
  const data=await usage(t,'full',null,['--run-since',start,'--until',end,'--full-days']);
  assert.deepEqual(data.days.map(w=>[w.start,w.end]),[
    ['2026-03-03T00:00:00Z','2026-03-04T00:00:00Z'],['2026-03-04T00:00:00Z','2026-03-05T00:00:00Z']]);
  assert.equal(data.run.end,end);
  assert.equal(renderUsage({cloudflare:data}).match(/D1 存储样本/g).length,2);
  assert.equal(data.days[0].account.storageSample.latest,'2026-03-03T23:50:00Z');
});

test('批量查询官方证明的 Worker 与 D1 用量计入索引读取', async t => {
  const root = await mkdtemp(join(tmpdir(),'proof-cost-'));
  t.after(() => rm(root,{recursive:true}));
  const file = join(root,'operations.private');
  const event = {kind:'worker', at:Date.now(), status:200, d1:{queries:2,read:5,written:0}};
  await writeFile(file, ['/v1/index','/v1/proofs'].map(route => JSON.stringify({...event,route})).join('\n'));
  await execute('node', ['actions/report/cost.mjs','build'], {env:{
    ...process.env, RUNNER_TEMP:root, NIXCACHE_OPERATIONS:file, GITHUB_RUN_ID:'42',
    GITHUB_RUN_ATTEMPT:'1', NIXCACHE_SYSTEM:'aarch64-darwin',
  }});
  const {rows} = JSON.parse(await readFile(join(root,'cost-build.json'),'utf8'));
  assert.equal(rows.length, 1);
  const [{group,requests,queries,rowsRead,rowsWritten}] = rows;
  assert.deepEqual({group,requests,queries,rowsRead,rowsWritten},
    {group:'index',requests:2,queries:4,rowsRead:10,rowsWritten:0});
});

async function audit(t,mode='billing') {
  const root=await mkdtemp(join(tmpdir(),'audit-'));
  t.after(()=>rm(root,{recursive:true,force:true}));
  const start='2026-03-03T00:00:00Z',end='2026-03-04T00:00:00Z';
  const cloudflare=await usage(t,mode,null,['--until',end,'--recheck-after','1']);
  const dir=join(root,'costs');
  await mkdir(dir);
  const sources=[];
  const estimates={};
  const group=(requests,queries,rowsRead,rowsWritten)=>({requests,queries,rowsRead,rowsWritten});
  async function stage(attempt,platform,events) {
    const env={...process.env,GITHUB_RUN_ID:'42',GITHUB_RUN_ATTEMPT:String(attempt),
      NIXCACHE_SYSTEM:platform,RUNNER_TEMP:root,NIXCACHE_OPERATIONS:join(root,'ops.private')};
    await writeFile(env.NIXCACHE_OPERATIONS,events.map(([route,queries,read,written,retry=false])=>JSON.stringify({
      at:Date.parse(start)+1000,route:'/v1/'+route,kind:'worker',status:200,d1:{queries,read,written},retry,key:token
    })).join('\n'));
    await execute('node',['actions/report/cost.mjs','build'],{env});
    const cost=await readFile(join(root,'cost-build.json'),'utf8');
    sources.push({runId:42,attempt,stage:'build',platform});
    await writeFile(join(dir,'cost-'+sources.length+'.json'),cost);
    return cost;
  }
  const first=await stage(1,'aarch64-darwin',[['reuse',4,400,10],['index',3,700,0]]);
  await writeFile(join(dir,'cost-reused.json'),first);
  await stage(1,'x86_64-linux',[['publish',6,2500,145],['publish',3,100,20,true]]);
  await stage(2,'x86_64-linux',[['renew',4,700,19],['verify',1,200,0],['gc',2,400,6]]);
  Object.assign(estimates,{reuse:group(1,4,400,8),index:group(1,3,700,0),publish:group(1,6,2500,145),
    retry:group(1,3,100,20),renewal:group(1,4,700,19),verify:group(1,1,200,0),cleanup:group(1,2,400,6)});
  const plan={scope:'daily',start,end,target:'production',accountDatabases:2,sources,estimates,notes:token,
    project:{cpuP99Ms:2,storageBytes:40_000_000},account:{ingestionBytes:200_000_000}};
  const report=join(root,'usage.json'), config=join(root,'plan.json');
  const check=async(ok=true)=>{
    await writeFile(report,JSON.stringify({cloudflare}));
    await writeFile(config,JSON.stringify(plan));
    const result=await execute('node',['actions/report/reconcile.mjs',report,dir,config]).catch(e=>e);
    assert.equal(result.code??0,ok?0:1,result.stderr);
    const raw=await readFile(report,'utf8');
    const output=JSON.parse(raw);
    const summary=renderUsage(output);
    assert.ok(!(raw+summary+result.stdout+result.stderr).includes(token));
    return {summary,...output.cloudflare.reconciliation};
  };
  return {check,cloudflare,plan,dir};
}

test('并行、重复附件和重跑分别核对，登记写行按实测与预估对照，重试不重计',async t=>{
  const {check}=await audit(t);
  const result=await check();
  assert.equal(result.verdict,'within');
  assert.deepEqual(result.groups.reuse.rowsWritten,{expected:8,actual:10,absolute:2,relativePercent:25});
  assert.equal(result.groups.index.rowsWritten.relativePercent,null);
  assert.equal(result.groups.publish.rowsWritten.actual,145);
  assert.equal(result.groups.retry.rowsWritten.actual,20);
  assert.deepEqual([result.succeeded,result.failed,result.retried],[7,0,1]);
  assert.equal(result.project.queries.actual,23);
  assert.equal(result.project.rowsWritten.expected,198);
  assert.equal(result.project.rowsWritten.actual,200);
  assert.equal(result.project.requests.actual,7);
  assert.equal(result.unattributed.rowsRead,0);
  assert.equal(result.other.requests,1993);
  assert.equal(result.project.cpuP99Ms.relativePercent,25);
  assert.equal(result.project.storageBytes.absolute,10_000_000);
  assert.equal(result.account.ingestionBytes.relativePercent,25);
  assert.equal(result.account.requests.actual,2000);
  assert.equal(result.account.requests.expected,null);
  assert.match(result.summary,/账户合计.*共享摄入.*200000000.*250000000/);
  assert.match(result.summary,/复用登记.*写行.*8.*10.*2.*25/);
  assert.match(result.summary,/无法归因/);
});

test('原生采集、报告与正式判定共用日额度边界，项目恰好一半、账户恰好用完时通过',async t=>{
  const {cloudflare,plan,check,dir}=await audit(t,'billing-limit');
  const source={runId:43,attempt:1,stage:'repair'};
  plan.sources.push(source);
  // 其余作业分别占 7 次、23 条查询、5000 读行和 200 写行，维护作业补足日常目标。
  plan.estimates.maintenance={requests:49_993,queries:49_977,rowsRead:2_495_000,rowsWritten:49_800};
  const at=Date.parse(plan.start)+1000;
  await writeFile(join(dir,'cost-repair.json'),JSON.stringify({...source,target:'production',rows:[{
    ...plan.estimates.maintenance,day:'2026-03-03',firstAt:at,lastAt:at,group:'maintenance',failed:0,missing:0,retry:false,
  }]}));
  const result=await check();
  assert.match(result.summary,/100000 请求、5000000 读行和 100000 写行/);
  for (const [point,percent] of [[cloudflare.daily.project,50],[cloudflare.daily.account,100]]) {
    for (const field of ['requests','rowsRead','rowsWritten']) {
      assert.equal(point[field+'Percent'],percent);
      point[field]++;
      assert.equal((await check(false)).verdict,'over');
      point[field]--;
    }
  }
});

test('正式验收拒绝采样、错窗、项目其他流量、缺项、缺来源、重复冲突和超额',async t=>{
  const {cloudflare:cf,plan,check,dir}=await audit(t);
  const {daily:d}=cf;
  const cases=[
    [d.account,'workerSampleInterval',2,'sampled'],
    [d.project,'d1SampleInterval',null,'sampled'],
    [d.project,'requests',8,'unattributed'],
    [d.account,'ingestionBytes',null,'ingestion'],
    [cf.initial.daily,'start','2026-03-03T00:00:01Z','window'],
    [cf,'measuredAt',cf.initial.measuredAt,'window'],
    [d.project,'cpuP99Ms',null,'metrics'],
    [d.account,'storageSample',null,'storage'],
    [plan,'accountDatabases',3,'storage'],
    [plan.estimates.index,'rowsWritten',undefined,'forecast'],
    [plan,'sources',plan.sources.slice(1),'sources'],
    [plan,'target','benchmark','window'],
    [plan,'scope','run','window'],
    [d.account,'ingestionBytes',250_000_001,'over'],
    [d.project,'rowsWritten',50_001,'over'],
  ];
  for (const [obj,key,value,reason] of cases) {
    const saved=obj[key];
    obj[key]=value;
    const result=await check(false);
    assert.ok(result.reasons.includes(reason),key);
    assert.match(result.summary,/未通过|不能判定/);
    obj[key]=saved;
  }
  const clone=JSON.parse(await readFile(join(dir,'cost-1.json')));
  clone.rows[0].rowsWritten=0;
  await writeFile(join(dir,'cost-reused.json'),JSON.stringify(clone));
  const result=await check(false);
  assert.ok(result.reasons.includes('sources'));
  assert.equal(result.groups.reuse.rowsWritten.actual,null);
});

test('日常附带用量失败时保留部分结果并仅告警',async t=>{
  const result=await usage(t,'action-error');
  assert.equal(result.complete,false);
  assert.equal(result.run.project.requests,1000);
  assert.equal(result.daily.account.requests,null);
});

test('正式整次运行核对跨日分段，分日数据矛盾或范围有缺口均不能判定',async t=>{
  const {cloudflare:cf,plan,check,dir}=await audit(t);
  plan.scope='run';
  const midnight=plan.start;
  plan.start='2026-03-02T23:50:00Z';
  plan.end='2026-03-03T00:50:00Z';
  for (const data of [cf,cf.initial]) {
    data.runId=42;
    data.attempt=2;
    const first={...data.daily,start:plan.start,end:midnight};
    for (const scope of ['project','account']) {
      first[scope]={...data.daily[scope],requests:0,queries:0,readQueries:0,writeQueries:0,rowsRead:0,rowsWritten:0,
        cpuP50Ms:null,cpuP99Ms:null};
    }
    data.run={...data.daily,start:plan.start,end:plan.end,slices:[first,{...data.daily,end:plan.end}]};
    const beforeDay={...structuredClone(data.daily),start:'2026-03-02T00:00:00Z',end:midnight};
    for (const scope of ['project','account']) {
      Object.assign(beforeDay[scope].storageSample,{earliest:before(midnight,10),latest:before(midnight,10)});
    }
    data.days=[beforeDay,data.daily];
  }
  assert.equal((await check()).verdict,'within');
  // 云端分日为 0 和 7，客户端把其中一条挪到前一天后总量仍是 7。
  const file=join(dir,'cost-2.json');
  const raw=await readFile(file,'utf8');
  const swapped=JSON.parse(raw);
  const at=Date.parse(midnight)-1000;
  Object.assign(swapped.rows[0],{day:'2026-03-02',firstAt:at,lastAt:at});
  await writeFile(file,JSON.stringify(swapped));
  const mismatch=await check(false);
  assert.ok(mismatch.reasons.includes('unattributed'));
  assert.equal(mismatch.unattributed.requests,0);
  assert.deepEqual(mismatch.slices.map(s=>s.unattributed.requests),[-1,1]);
  assert.match(mismatch.summary,/UTC 分段无法归因的差额[\s\S]*\|-1\|[\s\S]*\|1\|/);
  swapped.rows[0].day='2026-03-03';
  await writeFile(file,JSON.stringify(swapped));
  assert.ok((await check(false)).reasons.includes('sources'));
  await writeFile(file,raw);
  cf.run.slices[0].project.rowsRead=1;
  assert.ok((await check(false)).reasons.includes('metrics'));
  cf.run.slices.shift();
  assert.ok((await check(false)).reasons.includes('window'));

  // 同一运行的第二次尝试只覆盖次日，前一天的存储和摄入也不属于它。
  plan.scope='round';
  plan.start=midnight;
  plan.sources=plan.sources.filter(item=>item.attempt===2);
  plan.estimates=Object.fromEntries(Object.entries(plan.estimates).filter(([key])=>
    ['renewal','verify','cleanup'].includes(key)));
  for (const data of [cf,cf.initial]) {
    data.round={...data.daily,end:plan.end,project:{...data.daily.project,
      requests:3,queries:7,readQueries:5,writeQueries:2,rowsRead:1300,rowsWritten:25}};
    data.days[0].account.ingestionBytes=null;
    data.days[0].complete=data.complete=false;
  }
  assert.equal((await check()).verdict,'within');
  cf.initial.days.pop();
  assert.ok((await check(false)).reasons.includes('window'));
});

test('成本附件只保留本次已完成的回执传输、续期冻结和验收分项，私有字段不公开',async t=>{
  const root=await mkdtemp(join(tmpdir(),'stage-cost-'));
  t.after(()=>rm(root,{recursive:true,force:true}));
  const env={...process.env,RUNNER_TEMP:root,GITHUB_RUN_ID:'42',GITHUB_RUN_ATTEMPT:'2',
    NIXCACHE_SYSTEM:'aarch64-darwin',NIXCACHE_OPERATIONS:join(root,'ops.private')};
  await writeFile(env.NIXCACHE_OPERATIONS,JSON.stringify({kind:'worker',route:'/v1/index',at:Date.now(),status:200}));
  const sample=async (stage,details)=>{
    const name=stage==='build'?'receipt':stage;
    await writeFile(join(root,name+'-timing.json'),JSON.stringify({attempt:2,elapsedMs:230,success:true,...details}));
    await execute('node',['actions/report/cost.mjs',stage],{env});
    const cost=await readFile(join(root,'cost-'+stage+'.json'),'utf8');
    assert.doesNotMatch(cost,/private-value/);
    return JSON.parse(cost).timing;
  };
  await mkdir(join(root,'verification'));
  await writeFile(join(root,'verification/download.json'),JSON.stringify({level:'light',paths:['private-value'],
    headsMs:131,probeMs:29,runtimeMs:-1,streamMs:'private-value',snapshotMs:0,manifestChecks:24,blobChecks:24}));
  for(const stage of ['build','renewal','freeze']) {
    assert.deepEqual(await sample(stage,{private:'private-value'}),{elapsedMs:230});
  }
  const timing=await sample('verify',{});
  assert.equal(timing.level,'light');
  assert.equal(timing.elapsedMs,230);
  assert.equal(timing.snapshotMs,0);
  assert.equal(timing.headsMs,131);
  assert.equal(timing.probeMs,29);
  assert.equal(timing.streamMs,null);
  assert.equal(timing.runtimeMs,null);
  assert.equal(timing.manifestChecks,24);
  assert.equal(timing.blobChecks,24);
  assert.equal(await sample('verify',{attempt:1}),null);
  assert.equal(await sample('build',{success:false}),null);
});
