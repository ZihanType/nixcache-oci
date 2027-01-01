import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { renderReuse } from '../report/format.mjs';
import { join } from 'node:path';
import { createHash } from 'node:crypto';
const { RUNNER_TEMP:dir } = process.env;
const prewarm = process.argv[2];
const read = name => JSON.parse(readFileSync(join(dir,name)));
try {
  const {round:{receipts},prepared:{frozen_at}} = read('publication.json');
  const platforms = [], missing = [];
  for (const [system,{body,attempt,digest}] of Object.entries(receipts)) {
    const {system:source,capture} = JSON.parse(body);
    try {
      if (source !== system || capture.attempt !== attempt ||
          digest !== 'sha256:'+createHash('sha256').update(body).digest('hex')) throw new Error();
      const sample = read('sample-'+system+'.json');
      if (sample.system !== system || sample.receipt !== digest) throw new Error();
      const {paths,timing} = sample;
      // 对照组标识只进入密文。导出时换成本次报告内的序号，不暴露输入和路径摘要。
      const digestOf = value => createHash('sha256').update(value).digest('hex');
      const comparable = capture.input && !paths.some(p=>p.source==='missing');
      const baseline = paths.filter(p=>p.role!=='probe').map(p=>[p.id,p.covered,p.source==='local']);
      platforms.push({system,paths,timing,performance:sample.performance,attempt:capture.attempt,
        input:capture.input ? digestOf(capture.input) : undefined,
        baseline:comparable ? digestOf(JSON.stringify(baseline)) : undefined});
    } catch { missing.push(system); }
  }
  if (missing.length) console.log('::warning::本次发布有平台缺少匹配的观测记录。');
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY,renderReuse({platforms,missing,systems:process.env.EXPECT_SYSTEMS.split(',')}));
  writeFileSync(join(dir,'observation.json'),JSON.stringify({measuredAt:new Date(frozen_at * 1000).toISOString(),
    purpose:prewarm === 'true' ? 'prewarm' : 'regular',platforms,missing}),{mode:0o600});
} catch { process.exitCode = 1; }
