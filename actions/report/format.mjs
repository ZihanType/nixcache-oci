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

// 平台内按去重后的捕获路径计数。覆盖率包括本地路径，实际复用率只看本机新增路径。
export function renderReuse({platforms,missing,systems}) {
  const rows = ['## 原发布快照的缓存复用', '',
    '| 平台 | 构建前私有覆盖 | 私有实际复用 | 全部缓存实际复用 | 来源未知 |',
    '|---|---:|---:|---:|---:|'];
  for (const {system,paths} of platforms) {
    assert.ok(systems.includes(system) && /^[a-z0-9_]+-[a-z0-9_]+$/.test(system));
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
