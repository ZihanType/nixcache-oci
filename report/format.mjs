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
  out += '|上传来源|本次上传|\n|---|---:|\n';
  for (const source of uploads.sources) out += `|${escape(source.label)}|${source.complete ? '' : '至少 '}${formatSize(source.bytes)}${source.complete ? '' : '（不完整）'}|\n`;
  out += '\n<sub>上传量记录 HTTP 客户端实际消费的请求体，包含失败重试，不含 HTTP/TLS 开销，不等于存储净增量；仅覆盖本工作流运行已取得记录的各次运行尝试。KB、MB、GB 按 1024 进位。</sub>\n';
  return out;
}
