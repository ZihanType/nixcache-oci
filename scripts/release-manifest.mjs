// 发布完成后写入内容散列；版本标签将指向包含这份清单的提交。
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
const revision = process.env.GITHUB_SHA;
const repository = process.env.GITHUB_REPOSITORY;
assert.match(revision ?? '', /^[a-f0-9]{40}$/);
assert.match(repository ?? '', /^[\w.-]+\/[\w.-]+$/);
const prefix = `https://github.com/${repository}/releases/download/bin-${revision}/`;
const directory = process.argv[2] ?? 'all-binaries';
function entry(name) {
  const data = readFileSync(join(directory, name));
  assert.ok(data.length > 0, name);
  return { url: prefix + name, hash: 'sha256-' + createHash('sha256').update(data).digest('base64') };
}
const manifest = { version: revision };
for (const name of ['nixcache-builder', 'nixcache-proxy']) {
  manifest[name] = Object.fromEntries(['x86_64-linux', 'aarch64-linux', 'aarch64-darwin'].map(system => [system, entry(name + '-' + system)]));
}
manifest['nixcache-worker'] = entry('nixcache-worker.tar.gz');
writeFileSync('nix/binaries.json', JSON.stringify(manifest, null, 2) + '\n');
