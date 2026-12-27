// 用真实打包和安装入口。仅把 GitHub 下载替换成内存响应。
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { execFileSync, spawnSync } from 'node:child_process';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';

test('安装同版 Wasm 和全部迁移，拒绝损坏、跨版本及迁移不符的发行件', t => {
  const root = mkdtempSync(join(tmpdir(), 'release-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const source = join(root, 'crates/nixcache-worker');
  for (const file of ['actions/install', 'actions/worker', 'crates/nixcache/Cargo.toml', 'crates/nixcache-worker/migrations']) {
    cpSync(file, join(root, file), { recursive: true });
  }
  mkdirSync(join(source, 'build/worker'), { recursive: true });
  writeFileSync(join(source, 'build/index.js'), 'export default {};');
  writeFileSync(join(source, 'build/worker/shim.mjs'), "export { default } from '../index.js';");
  writeFileSync(join(source, 'build/index_bg.wasm'), Buffer.from('0061736d01000000', 'hex'));
  const version = 'd'.repeat(40);
  const bundle = join(root, 'nixcache-worker.json');
  execFileSync(process.execPath, [resolve('scripts/package-worker.mjs'), bundle], {
    cwd: root, env: { GITHUB_SHA: version },
  });
  const original = readFileSync(bundle);
  const url = `https://github.com/ZihanType/nixcache-oci/releases/download/bin-${version}/nixcache-worker.json`;
  const manifest = data => ({ version, release: '13.0.0',
    worker: { url, hash: 'sha256-' + createHash('sha256').update(data).digest('base64') } });
  writeFileSync(join(root, 'fetch.mjs'), `
    import {readFileSync} from 'node:fs';
    globalThis.fetch = async url => {
      if (url !== '${url}') throw new Error('下载地址不符');
      return new Response(readFileSync('nixcache-worker.json'));
    };`);
  const run = (bytes, metadata) => {
    writeFileSync(bundle, bytes);
    writeFileSync(join(root, 'release-manifest.json'), JSON.stringify(metadata));
    return spawnSync(process.execPath, ['--import', './fetch.mjs', 'actions/worker/install.mjs'], { cwd: root, encoding: 'utf8' });
  };
  const invalid = Buffer.concat([original, Buffer.from(' ')]);
  assert.notEqual(run(invalid, manifest(original)).status, 0);
  const foreign = Buffer.from(original.toString().replace(version, 'f'.repeat(40)));
  assert.notEqual(run(foreign, manifest(foreign)).status, 0);
  const installed = join(source, 'build/index_bg.wasm');
  rmSync(join(source, 'build'), { recursive: true });
  const path = join(source, 'migrations/0001_production_index.sql');
  const migration = readFileSync(path);
  writeFileSync(path, 'SELECT 1;');
  assert.notEqual(run(original, manifest(original)).status, 0);
  assert.throws(() => readFileSync(installed), { code: 'ENOENT' });
  writeFileSync(path, migration);
  const ok = run(original, manifest(original));
  assert.equal(ok.status, 0, ok.stderr);
  assert.deepEqual(readFileSync(installed), Buffer.from('0061736d01000000', 'hex'));
});
