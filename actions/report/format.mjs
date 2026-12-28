// Summary 只展示 GHCR 的存储表示大小和实际上传请求体；以 1024 为换算进位。
import assert from 'node:assert/strict';

export function formatSize(bytes) {
  assert.ok(Number.isSafeInteger(bytes) && bytes >= 0, '大小必须是非负安全整数');
  if (bytes === 0) return '0 KB';
  const units = ['KB', 'MB', 'GB', 'TB', 'PB'];
  let value = bytes / 1024, unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
  let precision = value < 1 ? 3 : 2;
  // 避免舍入后出现 1024.00 KB 之类应当继续进位的展示值。
  if (Number(value.toFixed(precision)) >= 1024 && unit < units.length - 1) {
    value /= 1024; unit++; precision = 2;
  }
  return `${value.toFixed(precision)} ${units[unit]}`;
}

const escape = text => String(text).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;').replaceAll('|', '&#124;').replaceAll('\n', ' ');

export function renderReport(report) {
  const { inventory } = report;
  const parts = inventory.categories;
  assert.equal(parts.reduce((sum, part) => sum + part.bytes, 0), inventory.totalBytes, '分类之和必须等于可核算总量');
  let out = '## GHCR 存储占用\n\n';
  out += `|GHCR 可核算占用<sup>1, 2</sup>${inventory.complete ? '' : '（不完整）'}|\n|---:|\n`;
  out += `|**${formatSize(inventory.totalBytes)}**|\n\n`;
  out += `采集时间：${escape(report.startedAt)} 至 ${escape(report.measuredAt)}。\n\n`;
  if (!inventory.complete) out += `> ⚠️ **统计不完整：** ${[...new Set(inventory.issues)].map(escape).join('；')}。\n\n`;
  out += '|存储内容²|实际占用|\n|---|---:|\n';
  for (const part of parts) out += `|${escape(part.label)}|${formatSize(part.bytes)}|\n`;
  // 主体只引用编号，固定注意事项置底并使用 GitHub 支持的小字标签。
  out += '\n<sub>¹ 存在不可观测占用：无可读取记录引用的孤立 blob、删除后的后台保留及中断上传临时数据无法完整核算，未计入上述占用，也不视为零。<br>';
  out += '² 所有对象按内容摘要在整个包内去重，按 GHCR 实际保存格式计量；KB、MB、GB 按 1024 进位。</sub>\n';
  return out;
}

export function renderUploadReport({uploads}) {
  let out = '## 本次实际上传量\n\n';
  out += `**${uploads.complete ? '' : '至少 '}${formatSize(uploads.bytes)}**${uploads.complete ? '' : '（不完整）'}\n\n`;
  if (!uploads.complete) out += `> ⚠️ **上传计量不完整：** ${[...new Set(uploads.issues)].map(escape).join('；')}。\n\n`;
  if (uploads.sources.some(s => /^nixcache-upload-(build-|publish-)/.test(s.key))) {
    const duplicates = uploads.complete && Number.isSafeInteger(uploads.duplicateBytes) ? formatSize(uploads.duplicateBytes) : '未知';
    const count = uploads.complete && Number.isSafeInteger(uploads.distinctBodies) ? uploads.distinctBodies : '未知';
    const overhead = uploads.complete && Number.isSafeInteger(uploads.indexBytes) ? formatSize(uploads.indexBytes) : '未知';
    out += `构建与发布的请求体去重后 ${count} 份，重复发送 ${duplicates}，索引与账本 ${overhead}。重复发送和索引开销已计入总量。\n\n`;
  }
  out += '|上传来源|本次上传|\n|---|---:|\n';
  for (const source of uploads.sources) out += `|${escape(source.label)}|${source.complete ? '' : '至少 '}${formatSize(source.bytes)}${source.complete ? '' : '（不完整）'}|\n`;
  out += '\n<sub>上传量记录 HTTP 客户端实际消费的请求体，包含失败重试，不含 HTTP/TLS 开销，不等于存储净增量；仅覆盖本工作流运行已取得记录的各次运行尝试。KB、MB、GB 按 1024 进位。</sub>\n';
  return out;
}

export function renderUsage({cloudflare}) {
  const time = s => /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$/.test(s) ? s : '未知';
  const ms = n => Number.isFinite(n) ? n.toFixed(3)+' ms' : '未知';
  const rate = p => p > 0 && p < 0.01 ? '<0.01%' : p.toFixed(2)+'%';
  const quota = (n,p,fmt=String) => Number.isFinite(n) ? fmt(n)+' ('+
    (Number.isFinite(p) ? rate(p) : '未知')+')' : '未知';
  let out = '## Cloudflare 免费额度\n\n';
  const id = n=>Number.isSafeInteger(n) && n>0 ? n : '未知';
  const target = ['production','benchmark','cold-a','cold-b'].includes(cloudflare.target)?cloudflare.target:'未知';
  out += '运行 '+id(cloudflare.runId)+' · 尝试 '+id(cloudflare.attempt)+' · 目标 '+target+'。';
  if (cloudflare.initial) out += '首次采集 '+time(cloudflare.initial.measuredAt)+'，同窗口复查 '+time(cloudflare.measuredAt)+'。首次结果保存在附件。';
  out += '以下窗口可重叠，不能相加。\n\n';
  const days=cloudflare.days?.length?cloudflare.days:[cloudflare.daily];
  const windows = [['整次运行',cloudflare.run],['本次尝试',cloudflare.round],...days.map(day=>['UTC 当日',day])];
  for (const [title,window] of windows.flatMap(([name,w])=>[[name,w],...(w?.slices??[]).map(p=>[name+'分日',p])])) {
    if (!window) continue;
    out += '### '+title+'　'+time(window.start)+' 至 '+time(window.end)+'\n\n';
    if (window === cloudflare.round) out += '本次尝试覆盖 '+ms(window.durationMs)+'。\n\n';
    out += '|范围|Worker 请求|CPU P50|CPU P99|D1 查询（读 / 写）|D1 读行|D1 写行|平均采样间隔（Worker / D1）|\n';
    out += '|---|---:|---:|---:|---:|---:|---:|---:|\n';
    for (const [name,data] of [['账户',window.account],['项目',window.project]]) {
      const cpu = n => data.requests===0 ? '无样本' : ms(n);
      const pair = (a,b) => [a,b].map(n=>Number.isFinite(n)?n:'未知').join(' / ');
      out += '|'+[name,quota(data.requests,data.requestsPercent),cpu(data.cpuP50Ms),cpu(data.cpuP99Ms),
        pair(data.readQueries,data.writeQueries),quota(data.rowsRead,data.rowsReadPercent),
        quota(data.rowsWritten,data.rowsWrittenPercent),pair(data.workerSampleInterval,data.d1SampleInterval)].join('|')+'|\n';
    }
    out += '\n';
  }
  out += 'GraphQL 免费日额度按 100000 请求、5000000 读行和 100000 写行折算。CPU 分位数不能保证每次调用都在 10 ms 以内。采样间隔大于 1 时为估计值，数据可能延迟。项目用量不能推算账户余额。\n';
  for (const {account,project,end} of days) {
    out += '\n### D1 存储样本（截至 '+time(end)+' 的近 24 小时）\n\n';
    out += '|范围|各库最新样本合计（占上限）|观测库数|采样时刻（UTC）|\n|---|---:|---:|---|\n';
    for (const [name,{storageSample:s}] of [['账户',account],['项目',project]]) {
      const size = quota(s?.bytes,s?.percent,n=>n+' B');
      const when = s?.earliest === s?.latest ? time(s?.latest) : time(s.earliest)+' 至 '+time(s.latest);
      out += '|'+[name,size,Number.isSafeInteger(s?.databases)?s.databases:'未知',when].join('|')+'|\n';
    }
    out += '\n存储按账户 5 GB 和项目单库 500 MB 折算。仅汇总观测到的库，样本时刻可能不同，实时总量和剩余额度未知。\n';
    const bytes=account.ingestionBytes;
    const outcome=Number.isSafeInteger(bytes)?bytes>250_000_000?'超出':'未超出':'未知';
    out += '\n账户共享观测摄入（FOCUS v2）'+quota(bytes,account.ingestionPercent,n=>n+' B')+
      '，免费 500 MB/日，日常目标 250 MB，'+outcome+'。不以采样日志或追踪条数折算。\n';
  }
  if (cloudflare.reconciliation) out+=renderCosts(cloudflare.reconciliation);
  if (!cloudflare.complete) out += '\n部分指标未知，已保留可核实的数据。\n';
  return out;
}

function renderCosts(result) {
  const labels={reuse:'复用登记',publish:'发布',index:'索引',renewal:'续期',verify:'验证',
    maintenance:'维护',cleanup:'清理',retry:'重试',unknown:'未知',project:'项目合计',account:'账户合计'};
  const fields={requests:'Worker 请求',queries:'D1 查询',rowsRead:'读行',rowsWritten:'写行'};
  const totals={...fields,cpuP50Ms:'CPU P50（ms）',cpuP99Ms:'CPU P99（ms）',
    storageBytes:'存储样本（B）',ingestionBytes:'共享摄入（B）'};
  const number=n=>Number.isFinite(n)?Number(n.toFixed(4)):'未知';
  let out='\n### 用量核对\n\n';
  const reasons={window:'窗口、目标或复查时间不符',sampled:'有采样或采样未知',sources:'成本来源缺失或冲突',
    forecast:'预计值不完整',ingestion:'账户摄入量未知',metrics:'关键指标未知或矛盾',storage:'存储覆盖不足',
    unattributed:'有无法归因的流量或缺测',over:'超过免费基准或目标'};
  const verdict={within:'所列用量目标内',over:'未通过',unknown:'不能判定',informational:'日常参考，未作正式判定'};
  const scope={daily:'UTC 日',run:'整次运行',round:'本次尝试'};
  out+=(scope[result.scope]??'未知')+' · '+(verdict[result.verdict]??'未知')+'。'+
    result.reasons.map(k=>reasons[k]??'未知').join('，')+'\n\n';
  if (!result.groups) return out;
  out+='成本来源 '+number(result.sources)+' 份，成功响应 '+number(result.succeeded)+'，失败响应或中断 '+
    number(result.failed)+'，所有请求中重试 '+number(result.retried)+'，缺 D1 计量 '+number(result.missing)+'。';
  out+=result.verdict==='informational'?'预计合计来自客户端记录，分项无独立预测。\n\n':'预计值来自本次验收计划。\n\n';
  out+='|成本项|指标|预计|实测|绝对差|相对差|\n|---|---|---:|---:|---:|---:|\n';
  for (const [k,title] of Object.entries(labels)) {
    const group=k==='project'||k==='account'?result[k]:result.groups[k];
    if (!group) continue;
    for (const [key,name] of Object.entries(totals)) {
      const r=group[key];
      if (!r) continue;
      const diff=Number.isFinite(r.relativePercent)?r.relativePercent.toFixed(2)+'%':'不可计算';
      out+='|'+[title,name,number(r.expected),number(r.actual),number(r.absolute),diff].join('|')+'|\n';
    }
  }
  out+='\n分项来自请求和响应中的 D1 计量，重试已从原分类剔除。项目合计来自同窗 GraphQL。\n\n';
  out+='|指标|项目无法归因（云端减客户端）|账户其他流量（账户减项目）|\n|---|---:|---:|\n';
  for (const [key,name] of Object.entries(fields)) {
    out+='|'+[name,number(result.unattributed[key]),number(result.other[key])].join('|')+'|\n';
  }
  if (result.slices?.length) {
    out+='\n|UTC 分段无法归因的差额|请求|查询|读行|写行|\n|---|---:|---:|---:|---:|\n';
    for (const {start,end,unattributed} of result.slices) {
      out+='|'+[start+' 至 '+end,...Object.keys(fields).map(k=>number(unattributed[k]))].join('|')+'|\n';
    }
  }
  return out;
}

// 平台内按去重后的捕获路径计数。覆盖率包括本地路径，实际复用率只看本机新增路径。
export function renderReuse({platforms,missing}) {
  const rows = ['## 原发布快照的缓存复用', '',
    '| 平台 | 构建前私有覆盖 | 私有实际复用 | 全部缓存实际复用 | 来源未知 |',
    '|---|---:|---:|---:|---:|'];
  for (const {system,paths} of platforms) {
    assert.ok(/^(?:aarch64-darwin|x86_64-linux)$/.test(system));
    const items = paths.filter(p=>p.role!=='probe');
    assert.ok(items.every(p=>Number.isSafeInteger(p.bytes) && p.bytes>=0));
    const added = items.filter(p=>p.source!=='local');
    const known = !added.some(p=>p.source==='missing');
    const cached = p=>['private','rerun','crossRunner'].includes(p.source);
    const rate = (a,b) => b ? (100*a/b).toFixed(2)+'%' : '未知';
    const bytes = entries => entries.reduce((n,p)=>n+p.bytes,0);
    function pair(all, selected) {
      const subset = all.filter(selected);
      return rate(subset.length,all.length)+' / '+rate(bytes(subset),bytes(all));
    }
    rows.push('|'+[system,pair(items,p=>p.covered),known?pair(added,cached):'未知',
      known?pair(added,p=>cached(p)||p.source==='other'):'未知',
      known?added.filter(p=>p.source==='unknown').length:'未知'].join('|')+'|');
  }
  rows.push('', '分别按路径数 / 未压缩 NAR 字节计算。排除独立探针。实际复用率仅统计新增路径，来源未知仍计入分母。');
  if (missing.length) rows.push('缺少已认证观测记录的平台数为 '+missing.length+'。');
  return rows.join('\n')+'\n\n';
}
