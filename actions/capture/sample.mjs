import { readFileSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const hash = path => path.split('/').at(-1).slice(0,32);
export function sample(raw, baseline, evidence) {
  const {capture, outcomes, system} = JSON.parse(raw);
  const runtime = new Set(capture.runtime);
  const before = new Set(evidence?.before);
  const copies = evidence?.copies ?? {};
  const paths = capture.paths.map(item=>{
    const id = hash(item.path);
    const {kind,entry} = outcomes[id];
    const role = capture.probe === item.path ? 'probe' : runtime.has(item.path) ? 'runtime' : 'build';
    const [archive,stored,verified] = entry ? [entry.nar_digest,entry.narinfo_meta.file_size] : baseline[id] ?? [];
    if (kind !== 'official' && (!archive || !(stored>0))) throw new Error('归档计量缺失');
    const covered = baseline[id]?.[3] ?? (kind === 'reused');
    let source = 'unknown';
    if (role === 'probe') source = 'probe';
    else if (!Array.isArray(evidence?.before)) source = 'missing';
    else if (before.has(item.path)) source = 'local';
    else if (copies[item.path] === 'proxy' && covered && verified) source = 'private';
    else if ((copies[item.path] === 'external' && item.signatures.length) || (copies[item.path] === 'proxy' && kind === 'official')) source = 'other';
    return {id,role,bytes:item.narSize,archive,stored,refs:item.references.map(hash),covered,source};
  });
  return {system,paths,receipt:'sha256:' + createHash('sha256').update(raw).digest('hex')};
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { RUNNER_TEMP:dir, NIXCACHE_SYSTEM:system } = process.env;
  const read = name => readFileSync(join(dir,name),'utf8');
  try {
    const result=sample(read('receipt-'+system+'.json'), JSON.parse(readFileSync(join(process.env.NIXCACHE_BUILD_SESSION,'reused.json'),'utf8')),JSON.parse(read('reuse-evidence.json')));
    writeFileSync(join(dir,'sample.json'), JSON.stringify(result),{mode:0o600});
  } catch { process.exitCode = 1; }
}
