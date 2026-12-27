// 只接受 worker-build 的正式加载器和 Wasm。文件名固定，不解包外部路径。
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

export const files = ['index.js', 'worker/shim.mjs', 'index_bg.wasm'];

export function migrations(source) {
  const names = readdirSync(join(source, 'migrations')).sort();
  assert.ok(names.length && names.every(name => /^\d{4}_[a-z_]+\.sql$/.test(name)));
  return Object.fromEntries(names.map(name => {
    const sql = readFileSync(join(source, 'migrations', name), 'utf8');
    assert.ok(sql.trim());
    return [name, sql];
  }));
}
