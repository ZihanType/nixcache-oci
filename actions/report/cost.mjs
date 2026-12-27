// 只导出 UTC 日、运行、尝试、来源和可加总的数值。看不到响应的请求仍计数，D1 保持未知。
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { operations, optional, valid } from './performance.mjs';

const groups = {
  reuse:['reuse','prepare'],
  publish:['official','publish','batch','publish-status','publish-close','publish-cancel'],
  index:['index','changes','lookup','proofs'],
  renewal:['registered','renew'],
  verify:['verify','freeze'],
  cleanup:['gc'],
  maintenance:['backup','inventory','recover','repair','repair-recovered','retries'],
};
const routes = new Map(Object.entries(groups).flatMap(([group,list])=>list.map(path=>['/v1/'+path,group])));
const {RUNNER_TEMP:dir,GITHUB_RUN_ID:run,GITHUB_RUN_ATTEMPT:attempt,NIXCACHE_SYSTEM:system,
  NIXCACHE_OPERATIONS:file,NIXCACHE_USAGE_TARGET:target='production'}=process.env;
const stage = process.argv[2];

// 计时与成本共用运行、尝试和平台标识。原始验收结果可能有私有信息，只复制已知汇总字段。
function timing() {
  if (!['build','renewal','freeze','verify'].includes(stage)) return;
  const phase = stage==='build' ? 'receipt' : stage;
  const sample = optional(join(dir,phase+'-timing.json'));
  if (sample?.attempt!==+attempt || sample.success!==true || !valid(sample.elapsedMs)) return null;
  const result = {elapsedMs:sample.elapsedMs};
  if (stage==='verify') {
    const stats = optional(join(dir,'verification/download.json'));
    result.level = ['light','full'].includes(stats?.level) ? stats.level : null;
    for (const field of ['snapshotMs','headsMs','streamMs','probeMs','runtimeMs','privatePaths',
      'privateCount','blobChecks','manifestChecks','archives','streamBytes','proxyBytes']) {
      result[field] = valid(stats?.[field]) ? stats[field] : null;
    }
  }
  return result;
}

try {
  if (!['build','renewal','freeze','restore','verify','gc','inventory','backup','repair','repair-recovered','claim'].includes(stage) ||
      !['production','benchmark','cold-a','cold-b'].includes(target) ||
      ![run,attempt].every(n=>Number.isSafeInteger(+n)&&+n>0)) throw Error();
  const platform=stage==='build'?system:null;
  if (stage==='build' && !/^(aarch64|x86_64)-(darwin|linux)$/.test(platform)) throw Error();
  const times=new Map();
  const report=operations(file||join(dir,(stage==='build'?'operations':stage)+'.private'),event=>{
    if (event.kind!=='worker') return 'other';
    const group=routes.get(event.route)??'unknown';
    const day=new Date(event.at).toISOString().slice(0,10);
    const key=[day,group,event.retry===true].join('/');
    const t=times.get(key)??{day,group,retry:event.retry===true,firstAt:event.at,lastAt:event.at};
    t.firstAt=Math.min(t.firstAt,event.at);
    t.lastAt=Math.max(t.lastAt,event.at);
    times.set(key,t);
    return key;
  });
  if (!report || !times.size) throw Error();
  const rows=Array.from(times,([key,t])=>{
    const {worker,queries,read,written,failed,missing}=report.phases[key];
    return {...t,requests:worker,queries,rowsRead:read,rowsWritten:written,failed,missing};
  });
  writeFileSync(join(dir,'cost-'+stage+'.json'), JSON.stringify({
    runId:+run,attempt:+attempt,target,stage,platform,rows,timing:timing(),
  }),{mode:0o600});
} catch {
  console.log('::warning::缺少可核实的 Worker 阶段成本。');
  process.exitCode=1;
}
