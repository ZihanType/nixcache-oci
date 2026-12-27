// 在当前工作树的固定 cf、Vite 和 Rust Wasm 上预检。无管理凭据，所有 D1 操作必须显式使用 --local。
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

test('cf 实际构建只绑定独立 D1 和公开配置，能离线预检和重复应用全部迁移', async t => {
  const { n: read } = await import('../crates/nixcache-worker/node_modules/cf/dist/raw-fetch-1dbac3fb.mjs');
  assert.equal(typeof read, 'function');
  const state = mkdtempSync(join(tmpdir(), 'preflight-'));
  t.after(() => rmSync(state, { recursive: true, force: true }));
  const ref = name => 'example/ci/.github/workflows/' + name + '.yml@refs/heads/main';
  const env = {
    PATH: process.env.PATH, HOME: state, RUNNER_TEMP: state, CI: 'true',
    NIXCACHE_D1_ID: randomUUID(), NIXCACHE_REPO: 'example/cache',
    NIXCACHE_METADATA_URL: 'https://nixcache-metadata.example.workers.dev',
    NIXCACHE_PUBLIC_KEY: 'test-1:' + Buffer.alloc(32).toString('base64'),
    NIXCACHE_WORKFLOW_REF: ref('build'), NIXCACHE_GC_WORKFLOW_REF: ref('gc'),
    NIXCACHE_REPAIR_WORKFLOW_REF: ref('repair'),
    NIXCACHE_REPORT_WORKFLOW_REF: ref('report'), NIXCACHE_SOURCE_REFS: '[]',
    NIXCACHE_BACKUP_WORKFLOW_REFS: JSON.stringify([ref('gc'), ref('backup'), ref('deploy')]),
  };
  execFileSync(process.execPath, ['actions/worker/preflight.mjs'], { env });
  const config = JSON.parse(readFileSync('crates/nixcache-worker/.cloudflare/output/v1/workers/default/worker.config.json'));
  assert.equal(config.name, 'nixcache-metadata');
  assert.deepEqual(config.env.DB, { type: 'd1', name: config.name, id: env.NIXCACHE_D1_ID });
  assert.equal(config.previewUrls, false);
  assert.equal(config.workersDev, true);
  assert.deepEqual(config.observability, {
    enabled: true,
    redactQueryString: true,
    logs: { enabled: true, headSamplingRate: 1, invocationLogs: true, persist: true },
    traces: { enabled: true, headSamplingRate: 0.1, persist: true },
  });
  assert.equal(config.env.NIXCACHE_BACKUP_WORKFLOW_REFS.value, env.NIXCACHE_BACKUP_WORKFLOW_REFS);
  assert.equal(config.env.TEST_JWKS, undefined);
});
