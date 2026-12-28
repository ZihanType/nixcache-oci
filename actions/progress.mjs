import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

// 固定阶段、枚举和非负整数之外的字段一律不写入公开日志。
const stages = new Set(('计算捕获闭包|核对官方缓存|上传缺失归档|校验并准备 NAR 受控清单|读取索引和账本|' +
  '读取全局生产索引|读取全局分片|写入变更分片|读取上传时间账本|写入上传时间账本|提交全局索引和账本|' +
  '扫描未登记的孤立 NAR|检查包版本删除权限|删除 NAR 版本并确认结果|' +
  '核实回收候选|提交过期路径退出|删除版本并复核|提交回收检查点|' +
  '计算过期路径及存活引用|核对包可见性|校验平台回执|解码生产索引|复核包可见性|冻结生产清单|枚举缓存包版本').split('|'));
const numbers = 'finished total ms hits misses invalid stored writeErrors get head writes deletes retries retryMs waitMs'.split(' ');
export function formatProgress(e) {
  if (!e || !stages.has(e.stage) || !['捕获进度','发布进度','回收进度'].includes(e.prefix) ||
      !['完成','失败'].includes(e.status) || !numbers.every(k=>Number.isSafeInteger(e[k]) && e[k]>=0) ||
      e.finished > e.total) return null;
  return `[${e.prefix}] ${e.stage} ${e.finished}/${e.total} ${e.status}，用时 ${e.ms} ms` +
    ` | 缓存命中 ${e.hits}，未命中 ${e.misses}（无效 ${e.invalid}），写入 ${e.stored}，写入失败 ${e.writeErrors}` +
    ` | 调用 GET ${e.get} / HEAD ${e.head} / 写入 ${e.writes} / DELETE ${e.deletes}` +
    ` | 重试 ${e.retries} 次，退避 ${e.retryMs} ms，其他等待 ${e.waitMs} ms`;
}
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  for (const line of readFileSync(process.argv[2], 'utf8').split('\n').filter(Boolean)) {
    try {
      const summary = formatProgress(JSON.parse(line));
      if (summary) console.log(summary);
      else process.exitCode = 1;
    } catch { process.exitCode = 1; }
  }
}
