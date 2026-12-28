// 计量只读可信 Runner 上的本次事件，缺少边界时保留未知，不影响缓存操作。
import { appendFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { duration, ms, operations, optional, ghcrRows } from './performance.mjs';

const [, , stage, operation, status] = process.argv;
const { RUNNER_TEMP:dir, GITHUB_STEP_SUMMARY:summary, GITHUB_RUN_ATTEMPT:attempt } = process.env;
const names = {proxy:'代理启动',receipt:'回执加密和上传',renewal:'回执核对和发布准备',
  freeze:'提交生产快照',restore:'只读恢复快照',verify:'验收'};
const now = Date.now();
try {
  if (!Object.hasOwn(names,stage)) throw new Error();
  const file = join(dir,stage+'-timing.json');
  const metric = {attempt:Number(attempt),startedAtMs:now};
  if (operation==='end') {
    const start = optional(file);
    metric.startedAtMs = start?.attempt===metric.attempt ? start.startedAtMs : null;
    metric.finishedAtMs = now;
    metric.success = status==='0' || status==='success';
    metric.elapsedMs = duration(metric.startedAtMs,now);
    const remote = !['proxy','receipt'].includes(stage);
    if (remote) Object.assign(metric,operations(join(dir,stage+'.private'),()=>stage));
    const rows = ['### '+names[stage]+' · 第 '+metric.attempt+' 次尝试',
      (metric.success?'用时 ':'未成功，已用时 ')+ms(metric.elapsedMs)+'。'];
    if (stage==='freeze') {
      // 公共工作流在首次汇总平台作业前记录边界，含策略查询、交付计划和回读提交。
      const renewal = optional(join(dir,'publication-start.json'));
      metric.roundMs = duration(renewal?.attempt===metric.attempt ? renewal.startedAtMs : null,now);
      rows.push('统一发布 '+ms(metric.roundMs)+'。');
    }
    if (remote) rows.push(ghcrRows(metric));
    if (stage==='receipt') {
      const build = optional(join(dir,'reuse-evidence.json'));
      metric.deliveryMs = metric.success ? duration(build?.finishedAtMs,now) : null;
      rows.push('Nix 退出至加密回执交付 '+ms(metric.deliveryMs)+'。');
    }
    if (stage==='receipt' && !optional(join(dir,'sample.json'))?.performance) {
      rows.push('本平台缺少完整样本，保留已记录的请求。', ghcrRows(operations(join(dir,'operations.private'),()=> 'unknown')));
    }
    if (summary && stage!=='proxy') appendFileSync(summary,rows.join('\n\n')+'\n\n');
  }
  writeFileSync(file, JSON.stringify(metric), {mode:0o600});
} catch { console.log('::warning::缺少阶段计量。'); }
