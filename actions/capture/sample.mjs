import { appendFileSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { formatSize } from '../report/format.mjs';

const hash = path => path.split('/').at(-1).slice(0,32);
const valid = n => Number.isSafeInteger(n) && n >= 0;
const elapsed = (a,b) => valid(a) && valid(b) && b >= a ? b-a : null;

// 上传按 HTTP 客户端消费正文的时间计量，跨越边界的请求仅计入窗口内的分块。
function transfer(events,start,end) {
  const missing = {uploadBytes:null,overlapMs:null};
  if (elapsed(start,end) === null || !events?.length) return missing;
  const spans = [], requests = new Map();
  let initialized = false, uploadBytes = 0;
  for (const e of events) {
    if (e.event === 'journal' && e.version === 1) { initialized = true; continue; }
    if (e.event === 'begin' && !requests.has(e.id)) { requests.set(e.id,true); continue; }
    if (e.event !== 'end' || !requests.get(e.id) || !Array.isArray(e.timeline)) return missing;
    requests.set(e.id,false);
    let bytes = 0, last = 0;
    for (const [at,n] of e.timeline) {
      if (!valid(at) || at < last || !valid(n)) return missing;
      last = at;
      bytes += n;
      if (at >= start && at < end) uploadBytes += n;
    }
    if (bytes !== e.body_bytes) return missing;
    if (bytes) spans.push([Math.max(start,e.timeline[0][0]),Math.min(end,last)]);
  }
  if (!initialized || [...requests.values()].some(Boolean)) return missing;
  let overlapMs = 0, cursor = start;
  for (const [a,b] of spans.sort(([a],[b])=>a-b)) {
    overlapMs += Math.max(0,b-Math.max(cursor,a));
    cursor = Math.max(cursor,b);
  }
  return {uploadBytes,overlapMs};
}

export function sample(raw, baseline, evidence, {uploads,records=[],closedAtMs}={}) {
  const {capture, outcomes, system, origin} = JSON.parse(raw);
  const runtime = new Set(capture.runtime);
  const before = new Set(evidence?.before);
  const copies = evidence?.copies ?? {};
  const observed = new Map(records.filter(r=>r.built !== false).map(r=>[r.path,r.observedAtMs]));
  const {startedAtMs:start,finishedAtMs:end} = evidence ?? {};
  const timing = {buildMs:elapsed(start,end),finishMs:elapsed(end,closedAtMs),
    ...transfer(uploads,start,end),latencyMs:[],unknown:0};
  const paths = capture.paths.map(item=>{
    const id = hash(item.path);
    const {kind} = outcomes[id];
    const role = capture.probe === item.path ? 'probe' : runtime.has(item.path) ? 'runtime' : 'build';
    const {archive,stored,verified,covered=false,served} = baseline[id] ?? {};
    const entry = capture.private?.[id]?.entry;
    const publisher = entry?.origin;
    if (kind !== 'official' && (!archive || !(stored>0))) throw new Error('归档计量缺失');
    const mine = publisher?.runner_id && publisher.runner_id === origin?.runner_id &&
      publisher.run_id === origin.run_id && publisher.run_attempt === origin.run_attempt;
    // 同一归档可对应多个新路径。仅复用正文时也按本机新路径的索引生效时间计量，
    // 不增加上传字节。构建前已有的路径与其他机器先发布的路径没有本机发布延迟。
    const reusedBody = kind === 'reused' && !covered && mine && observed.has(item.path);
    if (role !== 'probe' && (kind === 'uploaded' || reusedBody)) {
      const delay = mine ? elapsed(observed.get(item.path),Date.parse(entry.added)) : null;
      if (delay === null) timing.unknown++;
      else timing.latencyMs.push(delay);
    }
    let source = 'unknown';
    if (role === 'probe') source = 'probe';
    else if (!Array.isArray(evidence?.before)) source = 'missing';
    else if (before.has(item.path)) source = 'local';
    else if (observed.has(item.path)) source = 'built';
    else if (copies[item.path] === 'proxy' && served && verified) {
      source = 'private';
      if (publisher?.run_id && publisher.run_id === origin?.run_id && publisher.run_attempt && origin.run_attempt) {
        if (publisher.run_attempt < origin.run_attempt) source = 'rerun';
        if (publisher.run_attempt === origin.run_attempt && publisher.runner_id && origin.runner_id &&
            publisher.runner_id !== origin.runner_id) source = 'crossRunner';
      }
    } else if ((copies[item.path] === 'external' && item.signatures.length) ||
               (copies[item.path] === 'proxy' && kind === 'official')) source = 'other';
    return {id,role,bytes:item.narSize,archive,stored,refs:item.references.map(hash),covered,source};
  });
  return {system,paths,timing,receipt:'sha256:' + createHash('sha256').update(raw).digest('hex')};
}

export function renderSample({paths,timing}) {
  const items = paths.filter(p=>p.role!=='probe');
  const count = source => items.filter(p=>p.source===source).length;
  const added = items.length-count('local')-count('missing');
  const cached = count('private')+count('rerun')+count('crossRunner');
  const measured = value => count('missing') ? '未知' : value;
  const ms = n => valid(n) ? n+' ms' : '未知';
  const latency = timing.latencyMs.toSorted((a,b)=>a-b);
  const median = latency[Math.ceil(latency.length/2)-1];
  const bytes = valid(timing.uploadBytes) ? formatSize(timing.uploadBytes) : '未知';
  return [
    '### 构建复用与发布耗时',
    '构建前覆盖 '+items.filter(p=>p.covered).length+' / '+items.length+'，新增路径中私有复制 '+
      measured(cached+' / '+added)+'，其中同轮跨机 '+measured(count('crossRunner'))+'，重跑 '+measured(count('rerun'))+'。',
    '构建 '+ms(timing.buildMs)+'，期间上传 '+bytes+'，传输与构建重叠 '+ms(timing.overlapMs)+'，收尾等待 '+ms(timing.finishMs)+'。',
    '完成至可读延迟中位数 '+ms(median)+'，已知 '+latency.length+' 个，未知 '+timing.unknown+' 个。',''
  ].join('\n\n');
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { RUNNER_TEMP:dir, NIXCACHE_SYSTEM:system, NIXCACHE_BUILD_SESSION:session, GITHUB_STEP_SUMMARY:summary } = process.env;
  const read = (...parts) => readFileSync(join(...parts),'utf8');
  const lines = file => read(file).split('\n').filter(Boolean).map(line=>JSON.parse(line));
  try {
    let uploads;
    try { uploads = lines(join(dir,'nixcache-uploads','stream.jsonl')); } catch { /* 未知上传量不影响复用率 */ }
    const result=sample(read(dir,'receipt-'+system+'.json'),JSON.parse(read(session,'reused.json')),
      JSON.parse(read(dir,'reuse-evidence.json')), {uploads,records:lines(join(session,'stream.jsonl')),
        closedAtMs:Math.floor(statSync(join(session,'receipt.json')).mtimeMs)});
    writeFileSync(join(dir,'sample.json'), JSON.stringify(result),{mode:0o600});
    if (summary) appendFileSync(summary,renderSample(result));
    if (result.timing.uploadBytes === null || result.paths.some(p=>p.source==='missing'))
      console.log('::warning::缺少部分计量或构建前基线，保留已核实的观测记录。');
  } catch { process.exitCode = 1; }
}
