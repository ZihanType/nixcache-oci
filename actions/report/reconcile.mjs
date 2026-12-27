// 输入是本机刚采集的用量报告、各作业的公开成本附件目录和可选的私有验收计划。
// 窗口与资源各自独立。来源按运行、尝试、平台和阶段去重，重试作为单独的成本项。
import { readdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { optional, valid } from './performance.mjs';

const metrics=['requests','queries','rowsRead','rowsWritten'];
const map=(f,keys=metrics)=>Object.fromEntries(keys.map(key=>[key,f(key)]));
const sum=rows=>map(key=>{
  const n=rows.reduce((n,row)=>n+(valid(row?.[key])?row[key]:NaN),0);
  return rows.length && valid(n)?n:null;
});
const delta=(a,b)=>map(key=>valid(a[key])&&valid(b[key])?a[key]-b[key]:null);
const groups=['reuse','publish','index','renewal','verify','maintenance','cleanup','retry','unknown'];

function compare(forecast,measured,keys=metrics) {
  return map(key=>{
    const parse=n=>valid(n)||(key.startsWith('cpu')&&Number.isFinite(n)&&n>=0)?n:null;
    const expected=parse(forecast?.[key]);
    const actual=parse(measured?.[key]);
    const absolute=expected!==null&&actual!==null?Math.abs(actual-expected):null;
    const relativePercent=absolute!==null&&expected>0?100*absolute/expected:null;
    return {expected,actual,absolute,relativePercent};
  },keys);
}

function identity({runId,attempt,stage,platform}) {
  return JSON.stringify([runId,attempt,stage,platform]);
}

function evidence(plan,cf,scope,window,problems) {
  const previous=cf.initial;
  const same=(a,b)=>a && b && a.start===b.start && a.end===b.end;
  if (!same(plan,window) || plan.target!==cf.target || !same(previous?.[scope],window) ||
      previous.target!==cf.target || previous.runId!==cf.runId || previous.attempt!==cf.attempt ||
      !(Date.parse(previous.measuredAt)<Date.parse(cf.measuredAt))) problems.add('window');
  // 一次采集可以覆盖比当前尝试更长的整次运行。首次与复查都按所选窗口取交集。
  const relevant=data=>(data?.days?.length?data.days:[data?.daily]).filter(day=>
    Date.parse(day?.start)<Date.parse(window.end) && Date.parse(day?.end)>Date.parse(window.start));
  const days=relevant(cf),old=relevant(previous);
  if (scope!=='daily' && (!valid(cf.runId)||!cf.runId||!valid(cf.attempt)||!cf.attempt)) problems.add('window');
  if (days.length>1 || window.slices?.length) {
    const slices=window.slices??[];
    if (slices.length!==days.length || days.some((day,i)=>{
      const part=slices[i];
      return !same(part,previous?.[scope]?.slices?.[i]) || part.start!==(i===0?window.start:day.start) ||
        part.end!==(i+1===days.length?window.end:day.end);
    })) problems.add('window');
    // 分位数不能按天求和。加性指标应与独立查询的整次总量一致。
    for (const key of ['project','account']) {
      const total=sum(slices.map(w=>w[key]));
      if (metrics.some(m=>total[m]!==window[key][m])) problems.add('metrics');
    }
  }
  const dayMs=24*60*60*1000;
  let cursor=Math.floor(Date.parse(window.start)/dayMs)*dayMs;
  for (const [i,day] of days.entries()) {
    if (!same(day,old[i]) || Date.parse(day.start)!==cursor || Date.parse(day.end)!==cursor+dayMs ||
        !(Date.parse(day.end)<=Date.parse(previous?.measuredAt))) problems.add('window');
    cursor+=dayMs;
    const project=day.project.storageSample,account=day.account.storageSample;
    if (!valid(account?.bytes) || !valid(project?.bytes) || project.databases!==1 ||
        !valid(plan.accountDatabases) || account.databases!==plan.accountDatabases ||
        account.bytes<project.bytes || ![account,project].every(s=>
          Date.parse(day.start)<=Date.parse(s.earliest) && Date.parse(s.earliest)<=Date.parse(s.latest)
          && Date.parse(s.latest)<Date.parse(day.end))) problems.add('storage');
    // 免费存储上限为单库 500 MB、账户 5 GB。这里比较可核实的样本，不能推断实时余额。
    if (account?.bytes>5_000_000_000 || project?.bytes>500_000_000) problems.add('over');
    if (!valid(day.account.ingestionBytes)) problems.add('ingestion');
    else if (day.account.ingestionBytes>250_000_000) problems.add('over');
  }
  if (cursor!==Math.ceil(Date.parse(window.end)/dayMs)*dayMs || days.length!==old.length) problems.add('window');
  // 各项独立对照 docs/operations.md 的免费基准。日常 50%，冷构建单次 80%。
  const cold=cf.target==='cold-a'||cf.target==='cold-b';
  if (cold && scope!=='run') problems.add('window');
  if (!window.complete || days.some(day=>!day.complete)) problems.add('metrics');
  for (const sample of new Set([...days,window,...(window.slices??[])])) {
    for (const point of [sample.account,sample.project]) {
      if (point.workerSampleInterval!==1 || point.d1SampleInterval!==1) problems.add('sampled');
      if (!point.complete || !metrics.every(k=>valid(point[k])) ||
          !valid(point.readQueries) || !valid(point.writeQueries) || point.queries!==point.readQueries+point.writeQueries ||
          (point.requests>0 && !(Number.isFinite(point.cpuP50Ms) && Number.isFinite(point.cpuP99Ms)
            && point.cpuP99Ms>=point.cpuP50Ms && point.cpuP50Ms>=0))) problems.add('metrics');
      if (point.cpuP99Ms>10) problems.add('over');
    }
    if (!Object.values(delta(sample.account,sample.project)).every(valid)) problems.add('metrics');
    if (days.includes(sample) && exceeds(sample.account,1)) problems.add('over');
  }
  if (exceeds(window.project,cold?0.8:0.5)) problems.add('over');
}

function exceeds(row,fraction) {
  return row.requests>100_000*fraction || row.rowsRead>5_000_000*fraction || row.rowsWritten>100_000*fraction;
}

function costsIn(dir,cf,scope,window,plan,problems) {
  const start=Date.parse(window.start),end=Date.parse(window.end);
  const sources=new Map();
  for (const file of readdirSync(dir,{recursive:true})) {
    if (!/(^|\/)cost-[^/]+\.json$/.test(file)) continue;
    const data=optional(join(dir,file));
    if (!data || !valid(data.runId) || !data.runId || !valid(data.attempt) || !data.attempt ||
        !Array.isArray(data.rows) || !data.rows.length) {
      problems.add('sources');
      continue;
    }
    if (data.target!==cf.target || (scope!=='daily'&&data.runId!==cf.runId)
      || (scope==='round'&&data.attempt!==cf.attempt)) continue;
    const key=identity(data);
    const selected=[];
    for (const row of data.rows) {
      if (!valid(row.firstAt) || !valid(row.lastAt) || row.firstAt>row.lastAt ||
          !valid(row.failed) || !valid(row.missing) || !valid(row.requests) || row.requests===0 ||
          row.failed>row.requests || row.missing>row.requests ||
          typeof row.retry!=='boolean' || !groups.includes(row.group) || row.group==='unknown') {
        problems.add('sources');
        continue;
      }
      if (row.lastAt<start || row.firstAt>=end) continue;
      if (row.firstAt<start || row.lastAt>=end ||
          ![row.firstAt,row.lastAt].every(at=>new Date(at).toISOString().slice(0,10)===row.day)) {
        problems.add('sources');
        continue;
      }
      if (row.missing || !metrics.every(k=>valid(row[k]))) problems.add('metrics');
      selected.push(row);
    }
    if (!selected.length) continue;
    if (sources.has(key) && !isDeepStrictEqual(selected,sources.get(key))) {
      problems.add('sources');
      sources.set(key,[]);
    } else {
      sources.set(key,selected);
    }
  }
  if (!sources.size || (plan && (!Array.isArray(plan.sources) || plan.sources.length!==sources.size ||
    !isDeepStrictEqual(new Set(plan.sources.map(identity)),new Set(sources.keys()))))) problems.add('sources');
  return {count:sources.size,rows:Array.from(sources.values()).flat()};
}

function reconcile(cf,dir,plan) {
  const scope=plan?.scope??(cf.run?'run':cf.round?'round':'daily');
  if (!['daily','run','round'].includes(scope) || !cf[scope]) {
    return {verdict:'unknown',reasons:['window']};
  }
  const window=cf[scope];
  const problems=new Set();
  const {count,rows}=costsIn(dir,cf,scope,window,plan,problems);
  const byGroup=Object.groupBy(rows,row=>row.retry?'retry':groups.includes(row.group)?row.group:'unknown');
  const costs={};
  const forecasts=[];
  for (const name of groups) {
    const forecast=plan?.estimates?.[name];
    if (!byGroup[name] && !forecast) continue;
    forecasts.push(forecast);
    costs[name]=compare(forecast,sum(byGroup[name]??[]));
  }
  const observed=sum(rows);
  // 只比较相同时段的量。存储是日末样本，整日共享摄入不能摊入任一尝试。
  const keys=[...metrics,'cpuP50Ms','cpuP99Ms'];
  if (scope==='daily') keys.push('storageBytes');
  const aggregate=point=>({...point,storageBytes:point.storageSample?.bytes});
  const project=compare({...plan?.project,...(plan?sum(forecasts):observed)},aggregate(window.project),keys);
  const account=compare(plan?.account,aggregate(window.account),scope==='daily'?[...keys,'ingestionBytes']:keys);
  const unattributed=delta(window.project,observed);
  const other=delta(window.account,window.project);
  if (!Object.values(unattributed).every(n=>n===0)) problems.add('unattributed');
  // 整次差额可能正负相抵。只有同一 UTC 切片的云端全零且确实没有事件时才按零核对。
  const slices=(window.slices??[]).map(({start,end,project})=>{
    const part=rows.filter(row=>row.firstAt>=Date.parse(start) && row.lastAt<Date.parse(end));
    const empty=!part.length && metrics.every(key=>project[key]===0);
    const unattributed=delta(project,empty?map(()=>0):sum(part));
    if (!Object.values(unattributed).every(n=>n===0)) problems.add('unattributed');
    return {start,end,unattributed};
  });
  if (plan) {
    evidence(plan,cf,scope,window,problems);
    if (!Object.values(sum(forecasts)).every(valid) ||
        Object.keys(plan.estimates??{}).some(k=>!groups.includes(k))) problems.add('forecast');
  }
  const verdict=!plan?'informational':problems.has('over')?'over':problems.size?'unknown':'within';
  const failed=rows.length?rows.reduce((n,r)=>n+r.failed,0):null;
  const succeeded=rows.length?observed.requests-failed:null;
  const retried=rows.length?rows.reduce((n,r)=>n+(r.retry?r.requests:0),0):null;
  const missing=rows.length?rows.reduce((n,r)=>n+r.missing,0):null;
  return {scope,verdict,reasons:[...problems],groups:costs,project,account,unattributed,other,slices,
    sources:count,succeeded,failed,retried,missing};
}

const [file,dir,config]=process.argv.slice(2);
try {
  const report=optional(file);
  const plan=config?optional(config):null;
  let assessment;
  try {
    if (config && !plan) throw Error();
    assessment=reconcile(report.cloudflare,dir,plan);
  } catch {
    // 计划或成本目录无效时，也必须覆盖上一次判定，原始采样仍可复查。
    assessment={verdict:'unknown',reasons:['sources']};
    process.exitCode=1;
  }
  report.cloudflare.reconciliation=assessment;
  writeFileSync(file,JSON.stringify(report,null,2));
  if (config && assessment.verdict!=='within') process.exitCode=1;
} catch {
  console.log('::warning::用量无法核对，保留已采集的指标。');
  process.exitCode=1;
}
