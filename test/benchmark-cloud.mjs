// Runner 只依赖身份、附件和分支模板。计量与部署留在管理机。
import assert from 'node:assert/strict';
import { createCipheriv, createDecipheriv, createHash, randomBytes } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { gzipSync, gunzipSync } from 'node:zlib';

export const name = 'nixcache-metadata-benchmark';
export function requireVacant(databases, workers) {
  assert.deepEqual(databases, []);
  assert.deepEqual(workers, []);
}

export function jobIdentity(env, url) {
  const { GITHUB_RUN_ID:run, GITHUB_RUN_ATTEMPT:attempt, GITHUB_REF:ref, GITHUB_REPOSITORY:repo } = env;
  assert.equal(env.RUNNER_OS, 'Linux');
  assert.equal(env.GITHUB_EVENT_NAME, 'push');
  assert.equal(repo, 'ZihanType/nixcache-oci');
  assert.match(ref, /^refs\/heads\/bench\/metadata-18-[0-9]+$/);
  assert.equal(env.GITHUB_WORKFLOW_REF, repo + '/.github/workflows/metadata-benchmark.yml@' + ref);
  for (const id of [run, attempt]) assert.match(id, /^[1-9]\d*$/);
  assert.match(url, /^https:\/\/nixcache-metadata-benchmark\.[a-z0-9-]+\.workers\.dev$/);
  return { run, attempt, ref, repo };
}

// 基准附件只在本次管理机和授权 Runner 间流转。GCM 使用 96 位随机 IV、128 位认证标签。
export function seal(record, key, label) {
  const iv = randomBytes(12);
  const cipher = createCipheriv('aes-256-gcm', key, iv);
  cipher.setAAD(Buffer.from(label));
  const body = cipher.update(gzipSync(JSON.stringify(record)));
  return Buffer.concat([iv, body, cipher.final(), cipher.getAuthTag()]);
}

export function snapshotEvidence(bytes) {
  return { snapshotBase64:bytes.toString('base64'), snapshotSha256:createHash('sha256').update(bytes).digest('hex') };
}

export function open(data, key, label) {
  const decipher = createDecipheriv('aes-256-gcm', key, data.subarray(0, 12));
  decipher.setAAD(Buffer.from(label));
  decipher.setAuthTag(data.subarray(-16));
  return JSON.parse(gunzipSync(Buffer.concat([decipher.update(data.subarray(12, -16)), decipher.final()])));
}

export function business(capture) {
  const probe = capture.probe.split('/').at(-1).slice(0,32);
  assert.ok(Object.hasOwn(capture.private, probe));
  const rows = [];
  for (const [key, item] of Object.entries(capture.private)) {
    if (key === probe) continue;
    const meta = item.entry.narinfo_meta;
    rows.push([key, meta.store_path, meta.nar_hash, [...meta.references].sort(), [...meta.signatures].sort(),
      item.entry.nar_digest, item.entry.nar_size, item.manifest_digest, meta.file_size]);
  }
  return createHash('sha256').update(JSON.stringify(rows.sort())).digest('hex');
}

// 只生成受限的工作流文本。模板放在 test 中，正常推送、拉取请求和主分支都不会触发。
export function workflow(stamp, client, size, change, seed, build, sha256, attempt = '1') {
  assert.match(stamp, /^\d{8,}$/);
  const compile = ['compile','tuning'].includes(client);
  const template = new URL('./benchmark-' + (compile ? client : 'sample') + '.yml.in', import.meta.url);
  const text = readFileSync(template, 'utf8').replaceAll('@STAMP@', stamp);
  if (compile) return text;
  assert.ok(['baseline','candidate','compact','narrow'].includes(client));
  assert.ok(['100','2500','5000','10000'].includes(size));
  assert.ok(['0','1','20'].includes(change));
  assert.match(seed, /^(?:-|[1-9]\d*)$/);
  assert.match(attempt, /^[1-9]\d*$/);
  assert.match(build, /^[1-9]\d*$/);
  assert.match(sha256, /^[a-f0-9]{64}$/);
  return text.replaceAll('@BUILD@', build).replaceAll('@SEED@', seed).replaceAll('@ATTEMPT@', attempt).replaceAll('@SIZE@', size)
    .replaceAll('@CHANGE@', change).replaceAll('@CLIENT@', client).replaceAll('@SHA256@', sha256)
    .replaceAll('@LABEL@', client === 'baseline' ? client : 'candidate');
}

export function resume(prior, run, attempt, size) {
  const sample = JSON.parse(prior['sample.json']);
  assert.ok(!prior.diagnostic && sample.verify.complete && sample.verify.level === 'light');
  for (const identity of [prior.identity, sample]) {
    assert.ok(identity.run === run && identity.attempt === attempt);
  }
  assert.equal(sample.paths, size);
  const baseReceipt = sample.seed ? prior['receipt.json'] : prior.baseReceipt;
  const registry = prior['registry.json'];
  const originRun = sample.seed ? run : prior.originRun;
  const originAttempt = sample.seed ? attempt : prior.originAttempt;
  assert.ok(registry && baseReceipt && originRun && originAttempt);
  return { registry, baseReceipt, originRun, originAttempt };
}

if (import.meta.main) process.stdout.write(workflow(...process.argv.slice(2)));

export function checkRegistry({ tags, blobs, manifests }, items) {
  const roots = new Set();
  for (const {entry, manifest_digest:control} of items) {
    const digest = entry.nar_digest;
    const tag = 'nixcache-nar-' + digest.slice('sha256:'.length);
    assert.ok(tags[tag] === control && blobs[digest] && manifests[control]);
    roots.add(tag);
  }
  assert.equal(roots.size, Object.keys(tags).filter(tag => tag.startsWith('nixcache-nar-')).length);
  return roots.size;
}
