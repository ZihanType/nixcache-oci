import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { release, target } from '../install/release.mjs';
import { files, migrations } from './package.mjs';

const source = resolve(import.meta.dirname, '../../crates/nixcache-worker');
const manifest = JSON.parse(readFileSync(new URL('../../release-manifest.json', import.meta.url)));
try {
  const asset = target(manifest, 'nixcache-worker.json', manifest.worker);
  // 发行预检在未上传前使用候选文件。正式 Action 只走固定清单的 HTTPS 下载。
  const data = process.argv[2] ? readFileSync(process.argv[2]) : await download(asset.url);
  assert.equal('sha256-' + createHash('sha256').update(data).digest('base64'), asset.hash);
  const bundle = JSON.parse(data);
  assert.equal(bundle.version, manifest.version);
  assert.equal(bundle.release, release);
  assert.deepEqual(bundle.migrations, migrations(source));
  assert.deepEqual(Object.keys(bundle.build), files);
  const entries = files.map(name => [name, Buffer.from(bundle.build[name], 'base64')]);
  for (const [name, bytes] of entries) {
    assert.ok(bytes.length);
    if (name.endsWith('.wasm')) assert.ok(WebAssembly.validate(bytes));
  }
  mkdirSync(join(source, 'build/worker'), { recursive: true });
  for (const [name, bytes] of entries) writeFileSync(join(source, 'build', name), bytes);
  console.log('Worker 和配套迁移校验通过');
} catch {
  console.error('::error::Worker 来源、版本、SHA-256 或迁移校验失败');
  process.exitCode = 1;
}

async function download(url) {
  // 与原生安装器统一，单次下载含正文最多两分钟。
  const response = await fetch(url, { signal: AbortSignal.timeout(120_000) });
  assert.ok(response.ok);
  return Buffer.from(await response.arrayBuffer());
}
