// 发布者与部署方使用相同的 cf 预检。迁移只作用于本机临时数据库。
import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { join } from 'node:path';
import { bindings, cf, name, source } from './config.mjs';
import { migrations } from './package.mjs';

const state = mkdtempSync(join(process.env.RUNNER_TEMP, 'worker-state-'));
let step = '核对授权范围';
try {
  const text = bindings(process.env);
  const id = process.env.NIXCACHE_D1_ID;
  step = '构建 Worker';
  cf(['build'], { ...text, NIXCACHE_D1_ID: id });
  step = '核对 Worker 入口、预览策略与资源绑定';
  const directory = join(source, '.cloudflare/output/v1/workers/default');
  const config = JSON.parse(readFileSync(join(directory, 'worker.config.json')));
  assert.equal(config.name, name);
  assert.equal(config.workersDev, true);
  assert.equal(config.previewUrls, false);
  const expected = Object.fromEntries(Object.entries(text).map(([key, value]) => [key, { type: 'text', value }]));
  assert.deepEqual(config.env, { ...expected, DB: { type: 'd1', name, id } });
  const [wasm] = Object.keys(config.manifest.modules);
  assert.equal(config.manifest.modules[wasm].type, 'wasm');
  assert.ok(readFileSync(join(directory, 'bundle', wasm)).equals(readFileSync(join(source, 'build/index_bg.wasm'))));
  step = '启动检查';
  cf(['workers', 'check', '--prebuilt', '--outfile', join(state, 'startup.cpuprofile')]);
  step = '部署预检';
  cf(['deploy', '--prebuilt', '--no-provision', '--dry-run']);
  step = '验证完整迁移和重复应用';
  const local = cmd => cf(['d1', 'migrations', cmd, id, '--dir', 'migrations', '--local', '--persist-to', state]);
  assert.deepEqual(JSON.parse(local('list')).map(row => row.Name), Object.keys(migrations(source)));
  local('apply');
  assert.deepEqual(JSON.parse(local('list')), []);
  local('apply');
  assert.deepEqual(JSON.parse(local('list')), []);
  console.log('cf 本机预检、资源绑定及迁移复验通过');
} catch {
  console.error(`::error::${step}失败，未连接生产资源`);
  process.exitCode = 1;
} finally {
  rmSync(state, { recursive: true, force: true });
}
