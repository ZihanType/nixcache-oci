// 每次 HTTP 尝试只归入发起时的一个阶段，重放也算成本。原始资源键只在私有日志去重。
import { readFileSync } from 'node:fs';

export const valid = n => Number.isSafeInteger(n) && n >= 0;
export const duration = (a,b) => valid(a) && valid(b) && a <= b ? b-a : null;
export const ms = n => valid(n) ? n+' ms' : '未知';
const number = n => valid(n) ? String(n) : '未知';

export function optional(file) {
  try { return JSON.parse(readFileSync(file)); } catch { return null; }
}

export function operations(file, phase) {
  let events;
  try {
    events = readFileSync(file,'utf8').trimEnd().split('\n').map(line=>JSON.parse(line));
    if (events.some(e=>!valid(e.at) || !['worker','manifest','head','download','write'].includes(e.kind))) return null;
  } catch { return null; }
  function summary(items) {
    const requests = items.filter(e=>e.kind==='worker');
    const known = requests.filter(e=>valid(e.d1?.queries) && valid(e.d1?.read) && valid(e.d1?.written));
    const total = {worker:requests.length, missing:requests.length-known.length,
      failed:items.filter(e=>!valid(e.status) || e.status>=400).length,
      write:items.filter(e=>e.kind==='write').length};
    for (const key of ['queries','read','written']) {
      total[key] = total.missing ? null : known.reduce((n,e)=>n+e.d1[key],0);
    }
    for (const kind of ['manifest','head','download']) {
      const keys = items.filter(e=>e.kind===kind).map(e=>e.key);
      total[kind] = keys.length;
      total[kind+'Unique'] = keys.every(Boolean) ? new Set(keys).size : null;
    }
    return total;
  }
  const phases = Object.entries(Object.groupBy(events,phase)).map(([k,v])=>[k,summary(v)]);
  // 分项已经计入原阶段和总数，按真实请求归类，保留每次重放的身份与登记开销。
  const byOperation = {};
  for (const [key,routes] of Object.entries({
    reuse:['/v1/reuse','/v1/prepare'], renew:['/v1/renew'],
  })) {
    const requests = events.filter(e=>e.kind==='worker' && routes.includes(e.route));
    if (requests.length) byOperation[key] = summary(requests);
  }
  return {total:summary(events),phases:Object.fromEntries(phases),byOperation};
}

const labels = {startup:'代理准备',build:'Nix 构建',finish:'收尾',unknown:'时间边界未知',
  renewal:'回执核对及续期',freeze:'冻结',verify:'验收',restore:'只读恢复'};
// 构建作业只汇总回环代理实际访问 GHCR 的请求，缺失记录不能用零代替。
export function ghcrRows(report) {
  if (!report?.total) return 'GHCR 请求计量未知。';
  const rows = ['|阶段|清单|正文检查|下载|写请求|非成功响应|', '|---|---:|---:|---:|---:|---:|'];
  for (const [phase,row] of [...Object.entries(report.phases),['total',report.total]]) {
    const pair = kind => number(row[kind])+'/'+number(row[kind+'Unique']);
    rows.push('|'+[phase==='total'?'总计':labels[phase] ?? '未知',
      pair('manifest'),pair('head'),pair('download'),number(row.write),number(row.failed)].join('|')+'|');
  }
  return rows.join('\n')+'\n\n清单、正文检查和下载分别列请求次数 / 不同资源数。包含重试及未命中的响应。';
}

export function remoteRows(report) {
  if (!report?.total) return '远端请求及 D1 计量未知。';
  const rows = ['|阶段|Worker|D1 查询|读行|写行|清单|正文检查|下载|写请求|非成功响应|缺 D1|',
    '|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|'];
  for (const [phase,row] of [...Object.entries(report.phases),['total',report.total]]) {
    const pair = kind => number(row[kind])+'/'+number(row[kind+'Unique']);
    rows.push('|'+[phase==='total'?'总计':labels[phase] ?? '未知', ...['worker','queries','read','written'].map(k=>number(row[k])),
      pair('manifest'),pair('head'),pair('download'),number(row.write),number(row.failed),number(row.missing)].join('|')+'|');
  }
  const names = {reuse:'复用登记',renew:'统一续期'};
  for (const [key,name] of Object.entries(names)) {
    const row = report.byOperation?.[key];
    if (row) rows.push('|其中'+name+'|'+['worker','queries','read','written'].map(k=>number(row[k])).join('|')+
      '|—|—|—|—|'+number(row.failed)+'|'+number(row.missing)+'|');
  }
  return rows.join('\n')+'\n\n清单、正文检查和下载分别列请求次数 / 不同资源数。包含重试及未命中的响应。';
}
