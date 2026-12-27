// 本机核对受保护原件。提交或展示时只取 summary 的汇总数字。
import assert from 'node:assert/strict';
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { basename, dirname, join, resolve } from 'node:path';
import { business, checkRegistry, open, snapshotEvidence } from './benchmark-cloud.mjs';
import { compare, costs, counts, discrepancy, pair, projectMetrics, quality, telemetry, windowFor } from './benchmark-metrics.mjs';
import { cpu } from './benchmark-cpu.mjs';
import { stages } from './benchmark-stages.mjs';

const root = resolve(process.argv[2]);
const only = process.argv[3];
const read = file => JSON.parse(readFileSync(file));
const key = Buffer.from(readFileSync(join(root, 'cipher'),'utf8').trim(), 'base64');
const sources = new Map();
const summary = [];
const failures = [];
const pending = [];
const records = new Map();
const interrupted = new Map();

function measure(folder, label, version) {
  const ref = basename(folder);
  const job = read(join(folder, 'job.json'));
  assert.equal(job.event, 'push');
  assert.equal(job.status, 'completed');
  assert.match(job.headBranch, /^bench\/metadata-18-\d+$/);
  assert.equal(String(job.attempt), ref.split('-')[1]);
  if (job.databaseId != null || job.conclusion !== 'success') {
    assert.equal(String(job.databaseId),ref.split('-')[0]);
  }
  if (job.conclusion !== 'success') {
    assert.ok(job.conclusion);
    failures.push({ ref, label, conclusion:job.conclusion });
    interrupted.set(label, Date.parse(job.updatedAt));
    return;
  }
  const record = open(readFileSync(join(folder,'report.bin')), key, label);
  const { run, attempt } = record.identity;
  assert.equal(ref, run + '-' + attempt);
  assert.equal('refs/heads/' + job.headBranch, record.identity.ref);
  assert.ok(record['sample.json'] && !record.diagnostic);
  const binary = Buffer.from(record.snapshotBase64, 'base64');
  assert.ok(binary.length && binary.includes('nixcache-artifact-v1'));
  assert.equal(snapshotEvidence(binary).snapshotSha256, record.snapshotSha256);
  const sample = JSON.parse(record['sample.json']);
  const receipt = JSON.parse(record['receipt.json']);
  assert.equal(sample.seed,record.seed === '-');
  const previous = sample.seed ? null : record.seed + '-' + record.seedAttempt;
  const origin = sample.seed ? ref : record.originRun + '-' + record.originAttempt;
  const prior = records.get(label);
  assert.equal(previous,prior?.ref ?? null);
  assert.equal(origin,prior?.origin ?? ref);
  const baseReceipt = sample.seed ? record['receipt.json'] : record.baseReceipt;
  if (prior) assert.ok(baseReceipt === prior.baseReceipt);
  const history = prior?.history ?? new Map();
  const before = history.size;
  for (const [hash, value] of Object.entries(receipt.capture.private)) history.set(hash, value);
  assert.equal(history.size,before + sample.uploaded);
  assert.equal(checkRegistry(JSON.parse(record['registry.json']), history.values()), history.size);
  const { times:t, system, verify } = sample;
  assert.ok(!prior || prior.verified <= t.start);
  records.set(label,{ref, origin, history, baseReceipt, verified:t.verified});
  assert.equal(verify.level, 'light');
  assert.ok(verify.complete && !verify.partialPlatforms);
  assert.equal(verify.round, Number(attempt));
  assert.deepEqual(verify.attempts, { [system]:Number(attempt) });
  assert.equal(sample.run, run);
  assert.equal(sample.attempt, attempt);
  const condition = [system, sample.paths, sample.change, sample.seed].join('/');
  const match = { input:sample.input, evidence:business(receipt.capture) };
  if (sources.has(condition)) assert.deepEqual(sources.get(condition), match);
  sources.set(condition, match);

  const raw = readdirSync(folder).filter(file => /^cloud-\d+\.json$/.test(file)).sort();
  if (raw.length < 2) {
    pending.push(ref);
    return;
  }
  const initial = read(join(folder,raw[0]));
  const last = read(join(folder,raw.at(-1)));
  pair(initial, last);
  assert.equal(last.version, version);
  assert.equal(last.run, run);
  assert.equal(last.attempt, attempt);
  assert.equal(last.label, label);
  assert.deepEqual({ start:last.start, end:last.end }, windowFor(t.start, t.verified));
  for (const entry of [initial,last]) {
    if (entry.graphql?.versionWorkers) {
      const {project,workerSource,workersInterval} = entry;
      assert.deepEqual({project,workerSource,workersInterval},projectMetrics(entry.graphql,version));
    }
  }
  const rows = record.operations?.trim().split('\n').filter(Boolean).map(row => JSON.parse(row)) ?? [];
  const cpuFile = join(folder,'cpu.json');
  const histogram = existsSync(cpuFile) ? read(cpuFile) : null;
  if (histogram) {
    assert.ok(histogram.version === version && histogram.start === last.start && histogram.end === last.end);
    assert.deepEqual(histogram.summary, cpu(counts(histogram.data), counts(last.routes)));
  }
  const archive = JSON.parse(record['archive.json']);
  const get = (section, method, since) => new Set(archive.filter(a =>
    a.start >= since && a.start < t.verified && a.op === method && a.status === 200 && a.path.includes(section))
    .map(a => a.path.split('/').at(-1)));
  const bodies = get('/blobs/', 'HEAD', t.frozen);
  const controls = get('/manifests/', 'GET', label === 'baseline' ? t.start : t.frozen);
  for (const {entry} of Object.values(receipt.capture.private)) {
    assert.ok(bodies.has(entry.nar_digest));
    assert.ok(controls.has('nixcache-nar-' + entry.nar_digest.slice('sha256:'.length)));
  }
  const timing = stages(t);
  const estimate = read(join(root, 'plan.json'))[label]?.[condition] ?? null;
  const measured = costs(rows,last.start,last.end);
  const check = join(dirname(folder), 'before-' + record.seed + '.json');
  const startup = existsSync(check) ? read(check) : null;
  if (startup) assert.ok(startup.at < t.start && startup.paths === before);
  const item = { ref, label, condition, client:record.expectedHash, seed:record.seed, timing,
    previous, origin, before, measuredPaths:startup?.paths ?? null,
    start:last.start, end:last.end, initial:initial.project ?? null, project:last.project ?? null, account:last.account ?? null,
    storage:last.storage, reference:last.reference, firstReference:initial.reference,
    delay:last.at - initial.at, ...telemetry(last,rows,t,histogram), estimate, difference:compare(estimate,last.project),
    measured, discrepancy:discrepancy(measured,last.project), uploads:sample.uploaded,
    workerSource:last.workerSource ?? null, firstWorkerSource:initial.workerSource ?? null,
    workersInterval:last.workersInterval ?? last.graphql?.workers?.[0]?.avg?.sampleInterval ?? null,
    databaseInterval:last.graphql?.database?.[0]?.avg?.sampleInterval ?? null,
    bodyCalls:archive.filter(a => a.path.includes('/blobs/')).length,
    controlCalls:archive.filter(a => a.path.includes('/manifests/')).length,
    archives:archive.length, bodyChecks:bodies.size, downloads:get('/blobs/', 'GET', t.frozen).size };
  // 即使作业来不及上传附件，也可能已经发布新路径。先在失败结束后复核下一轮起点。
  if (interrupted.has(label) && startup?.at > interrupted.get(label) && startup.at < last.start) {
    interrupted.delete(label);
  }
  item.quality = interrupted.has(label) ? 'pending' : quality(item);
  if (item.quality === 'pending') pending.push(ref);
  summary.push(item);
}

try {
  process.umask(0o077);
  assert.equal(statSync(root).mode & 0o077, 0);
  assert.ok(!only || ['v12','candidate'].includes(only));
  for (const [dir,label] of [['v12','baseline'],['candidate','candidate']]) {
    if (only && dir !== only) continue;
    const folder = join(root, dir);
    const version = read(join(folder, 'versions.json'))[0].id;
    const runs = readdirSync(folder).filter(s => /^\d+-\d+$/.test(s));
    for (const name of runs.sort((a,b) => a.localeCompare(b, 'en', {numeric:true}))) measure(join(folder,name), label, version);
  }
  summary.sort((a,b) => a.start - b.start);
  for (const [index, row] of summary.entries()) {
    if (index) assert.ok(row.start >= summary[index-1].end);
  }
  const output = only ? 'summary-' + only + '.json' : 'summary.json';
  writeFileSync(join(root,output), JSON.stringify({ summary, failures, pending },null,2), { mode:0o600 });
  assert.ok(!pending.length && summary.length);
  if (!only) {
    const baseline = summary.filter(item => item.label === 'baseline');
    assert.ok(baseline.length);
    for (const row of baseline) {
      assert.ok(summary.some(other => other.label === 'candidate' && row.condition === other.condition && row.before === other.before));
    }
  }
  console.log('完成证据核对', summary.length, '其中仅作参考', summary.filter(row => row.quality === 'reference').length,
    '另列失败', failures.length, '不作正式额度判定');
} catch (error) {
  console.error('核对未通过', error.name, error.stack?.split('\n').filter(s => s.includes('benchmark-summary.mjs:')).join(' '));
  process.exitCode = 1;
}
