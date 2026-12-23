import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
const { RUNNER_TEMP:dir, NIXCACHE_PREWARM:prewarm } = process.env;
const read = name => JSON.parse(readFileSync(join(dir,name)));
try {
  const {plan,committed} = read('publication.json');
  const platforms = [], missing = [];
  for (const [digest,raw] of Object.entries(plan.receipts)) {
    const {system} = JSON.parse(raw);
    try {
      const sample = read('sample-'+system+'.json');
      if (sample.system !== system || sample.receipt !== digest) throw new Error();
      platforms.push({system,paths:sample.paths});
    } catch { missing.push(system); }
  }
  if (missing.length) console.log('::warning::本次发布有平台缺少匹配的观测记录。');
  writeFileSync(join(dir,'observation.json'),JSON.stringify({measuredAt:committed,
    purpose:prewarm === 'true' ? 'prewarm' : 'regular',platforms,missing}),{mode:0o600});
} catch { process.exitCode = 1; }
