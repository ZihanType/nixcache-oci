// 从本次构建产物生成候选清单，安装验证通过后才提交到仓库根目录。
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
const systems = ['x86_64-linux', 'aarch64-linux', 'aarch64-darwin'];
const manifest = {
  version: revision,
  nixcache: Object.fromEntries(systems.map(system => [system, entry('nixcache-' + system)])),
  'nixcache-worker': entry('nixcache-worker.tar.gz'),
};
writeFileSync('release-manifest.json', JSON.stringify(manifest, null, 2) + '\n');
