import { appendFileSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { duration as elapsed, optional, operations, ghcrRows, ms, valid } from '../report/performance.mjs';
import { formatSize } from '../report/format.mjs';

const hash = path => path.split('/').at(-1).slice(0,32);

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

export function sample(raw, baseline, evidence, {uploads,records=[],closedAtMs,dir,session}={}) {
  const {capture, outcomes, system, origin} = JSON.parse(raw);
  const runtime = new Set(capture.runtime);
  // 有代理会话时只认该会话在构建前记录的基线。公共工作流只提供复制事件与计时。
  const preparation = session ? optional(join(session,'preparation.json')) : null;
  const initial = session ? preparation?.before : evidence?.before;
  const before = Array.isArray(initial) ? new Set(initial) : null;
  const copies = evidence?.copies ?? {};
  const observed = new Map(records.filter(r=>r.built !== false).map(r=>[r.path,r]));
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
    // 同一归档可对应多个新路径。只统计本机从通知到核实候选的延迟，不能将其当成可读时间。
    const reusedBody = kind === 'reused' && capture.private?.[id]?.staged && mine;
    if (role !== 'probe' && (kind === 'uploaded' || reusedBody)) {
      const record = observed.get(item.path);
      // 补漏后成功的路径仍可从通知判断构建来源，失败尝试的结束时间不能当成核实时间。
      const delay = mine && record?.outcome === 'prepared' ? elapsed(record.observedAtMs,record.finishedAtMs) : null;
      if (delay === null) timing.unknown++;
      else timing.latencyMs.push(delay);
    }
    let source = 'unknown';
    if (role === 'probe') source = 'probe';
    else if (!before) source = 'missing';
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
  const result = {system,paths,timing,receipt:'sha256:' + createHash('sha256').update(raw).digest('hex')};
  if (dir && capture.attempt) {
    const reconciliation = optional(join(session,'reconciliation.json'));
    // 补查和同派生新增候选只在加密的平台样本中保留，与回执交叉核对。
    if (Array.isArray(reconciliation?.officialLookups)) {
      const queried = new Set(reconciliation.officialLookups);
      result.officialLookups = paths.map(p=>p.id).filter(id=>queried.has(id) && outcomes[id].kind==='official');
    }
    if (Array.isArray(reconciliation?.siblingCandidates)) {
      const staged = new Set(reconciliation.siblingCandidates);
      result.siblingCandidates = paths.map(p=>p.id).filter(id=>staged.has(id) && capture.private?.[id]?.staged);
    }
    result.performance = performanceReport(paths,capture,outcomes,evidence,{dir,session,reconciliation,preparation,uploads,closedAtMs});
  }
  return result;
}

// 路径指标沿用回执的去重集合，排除探针。不同证据维度允许重叠。
function performanceReport(paths, capture, outcomes, evidence, {dir,session,reconciliation,preparation,uploads,closedAtMs}) {
  const registration = optional(join(dir,'registration.json'));
  const proxy = optional(join(dir,'proxy-timing.json'));
  const drain = optional(join(session,'drained.json'));
  const items = paths.filter(p=>p.role!=='probe');
  const sources = (...types) => items.filter(p=>types.includes(p.source)).length;
  const measured = value => sources('missing') ? null : value;
  const reconciled = key => {
    if (!Array.isArray(reconciliation?.[key])) return null;
    const ids = new Set(reconciliation[key]);
    return items.filter(item=>ids.has(item.id)).length;
  };
  const counts = {
    total:items.length, local:measured(sources('local')), covered:items.filter(p=>p.covered).length,
    memory:reconciled('memory'), remote:reconciled('remote'), fallback:reconciled('fallback'),
    uploaded:items.filter(p=>outcomes[p.id].kind==='uploaded').length,
    copied:measured(sources('private','crossRunner','rerun','other')),
    crossRunner:measured(sources('crossRunner')), rerun:measured(sources('rerun')),
  };
  // 完全命中候选以无新上传为准，正式比较仍需按受保护记录匹配输入与基线。
  // 日常增量要求已有私有条目占多数，其余有新上传的轮次作为冷构建样本。
  const privateCount = items.filter(p=>outcomes[p.id].kind!=='official').length;
  const scenario = !items.length || capture.partial ? null : !counts.uploaded ? 'hit'
    : counts.covered*2>privateCount ? 'incremental' : 'cold';
  const {startedAtMs:start,finishedAtMs:end} = evidence;
  const began = [registration?.startedAtMs, proxy?.startedAtMs].filter(valid).toSorted((a,b)=>a-b)[0];
  const remote = operations(process.env.NIXCACHE_OPERATIONS || join(dir,'operations.private'), event=>
    elapsed(start,end)===null ? 'unknown' : event.at<start ? 'startup' : event.at<end ? 'build' : 'finish');
  return {attempt:capture.attempt,scenario,counts,status:evidence.status ?? null,
    startedAtMs:began,closedAtMs,buildStartedAtMs:start,buildFinishedAtMs:end,
    registrationMs:elapsed(registration?.startedAtMs,registration?.finishedAtMs),
    discoveryMs:elapsed(registration?.discoveryAtMs,registration?.discoveredAtMs),
    evaluationMs:elapsed(registration?.discoveredAtMs,registration?.evaluatedAtMs),
    selectionMs:elapsed(registration?.evaluatedAtMs,registration?.selectedAtMs),
    startupMs:elapsed(began,start),
    traversalMs:valid(preparation?.traversalMs) ? preparation.traversalMs : elapsed(evidence.traversalAtMs,start),
    indexMs:valid(preparation?.indexMs) ? preparation.indexMs : null,
    indexEntries:valid(preparation?.indexEntries) ? preparation.indexEntries : null,
    proxyMs:elapsed(proxy?.startedAtMs,proxy?.finishedAtMs),
    drainMs:elapsed(drain?.startedAtMs,drain?.finishedAtMs),
    reconcileMs:valid(reconciliation?.reconcileMs) ? reconciliation.reconcileMs : null,
    scopeMs:valid(reconciliation?.scopeMs) ? reconciliation.scopeMs : null,
    closureMs:valid(reconciliation?.closureMs) ? reconciliation.closureMs : null,
    sentBytes:transfer(uploads,0,Number.MAX_SAFE_INTEGER).uploadBytes,
    ...remote};
}

const scenarios = {hit:'完全命中候选',incremental:'日常增量',cold:'冷构建'};
function performanceSummary(report) {
  const {counts:c} = report;
  return ['### 第 '+report.attempt+' 次尝试 · '+(scenarios[report.scenario] ?? '样本待核实'),
    '构建前准备共 '+ms(report.startupMs)+'，目标登记 '+ms(report.registrationMs)+'（发现目标 '+ms(report.discoveryMs)+'，求值 '+ms(report.evaluationMs)+'，核对选定输出 '+ms(report.selectionMs)+'），代理启动 '+ms(report.proxyMs)+'。'+
    '代理并行遍历本地依赖 '+ms(report.traversalMs)+' 和加载验签索引 '+ms(report.indexMs)+'（'+(report.indexEntries ?? '未知')+' 条）。后台排空 '+ms(report.drainMs)+'。',
    '收尾核实登记范围 '+ms(report.scopeMs)+'，查询本机闭包 '+ms(report.closureMs)+'，核对与补漏 '+ms(report.reconcileMs)+'。',
    '不含探针共 '+c.total+' 条路径，本地已有 '+(c.local ?? '未知')+'，内存复用 '+(c.memory ?? '未知')+
    '，远端核对 '+(c.remote ?? '未知')+'，补漏 '+(c.fallback ?? '未知')+'，上传 '+c.uploaded+'，实际复制 '+(c.copied ?? '未知')+'。',
    '包含探针和重试的实际发送量 '+(valid(report.sentBytes)?formatSize(report.sentBytes):'未知')+'。',
    ghcrRows(report),''].join('\n\n');
}

export function renderSample({paths,timing}) {
  const items = paths.filter(p=>p.role!=='probe');
  const count = source => items.filter(p=>p.source===source).length;
  const added = items.length-count('local')-count('missing');
  const cached = count('private')+count('rerun')+count('crossRunner');
  const measured = value => count('missing') ? '未知' : value;
  const latency = timing.latencyMs.toSorted((a,b)=>a-b);
  const median = latency[Math.ceil(latency.length/2)-1];
  const bytes = valid(timing.uploadBytes) ? formatSize(timing.uploadBytes) : '未知';
  return [
    '### 构建复用与上传耗时',
    '构建前覆盖 '+items.filter(p=>p.covered).length+' / '+items.length+'，新增路径中私有复制 '+
      measured(cached+' / '+added)+'，其中同轮跨机 '+measured(count('crossRunner'))+'，重跑 '+measured(count('rerun'))+'。',
    '构建 '+ms(timing.buildMs)+'，期间上传 '+bytes+'，传输与构建重叠 '+ms(timing.overlapMs)+'，收尾等待 '+ms(timing.finishMs)+'。',
    '通知至候选核实延迟中位数 '+ms(median)+'，已知 '+latency.length+' 个，未知 '+timing.unknown+' 个。',''
  ].join('\n\n');
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { RUNNER_TEMP:dir, NIXCACHE_SYSTEM:system, NIXCACHE_BUILD_SESSION:session, GITHUB_STEP_SUMMARY:summary } = process.env;
  const read = (...parts) => readFileSync(join(...parts),'utf8');
  const lines = file => read(file).split('\n').filter(Boolean).map(line=>JSON.parse(line));
  try {
    let uploads;
    try { uploads = lines(join(dir,'nixcache-uploads','stream.jsonl')); } catch { /* 未知上传量不影响复用率 */ }
    const raw = read(dir,'receipt-'+system+'.json');
    const evidence = JSON.parse(read(dir,'reuse-evidence.json'));
    const closedAtMs = Math.floor(statSync(join(session,'receipt.json')).mtimeMs);
    const result=sample(raw,JSON.parse(read(session,'reused.json')),evidence,
      {uploads,records:lines(join(session,'stream.jsonl')),closedAtMs,dir,session});
    writeFileSync(join(dir,'sample.json'), JSON.stringify(result),{mode:0o600});
    if (summary) appendFileSync(summary,renderSample(result)+(result.performance ? performanceSummary(result.performance) : ''));
    if (result.timing.uploadBytes === null || result.paths.some(p=>p.source==='missing'))
      console.log('::warning::缺少部分计量或构建前基线，保留已核实的观测记录。');
  } catch { process.exitCode = 1; }
}
