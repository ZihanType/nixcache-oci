// 将锁定版本的 worker-build 输出与同次提交的 D1 迁移封装为一个可校验的文件。
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { release } from '../actions/install/release.mjs';
import { files, migrations } from '../actions/worker/package.mjs';

const source = 'crates/nixcache-worker';
const version = process.env.GITHUB_SHA;
assert.match(version, /^[a-f0-9]{40}$/);
const build = Object.fromEntries(files.map(name => {
  const data = readFileSync(join(source, 'build', name));
  assert.ok(data.length);
  if (name.endsWith('.wasm')) assert.ok(WebAssembly.validate(data));
  return [name, data.toString('base64')];
}));
writeFileSync(process.argv[2], JSON.stringify({ version, release, build, migrations: migrations(source) }));
