import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { resolve } from 'node:path';

export const source = resolve(import.meta.dirname, '../../crates/nixcache-worker');
export const name = 'nixcache-metadata';

export function bindings(env) {
  assert.match(env.NIXCACHE_D1_ID, /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/);
  assert.match(env.NIXCACHE_REPO, /^[a-z0-9_.-]+\/[a-z0-9_.-]+$/);
  assert.match(env.NIXCACHE_PUBLIC_KEY, /^[\w.-]+:[A-Za-z0-9+/]{43}=$/);
  assert.match(env.NIXCACHE_METADATA_URL, /^https:\/\/nixcache-metadata\.[a-z0-9-]+\.workers\.dev$/);
  const { NIXCACHE_WORKFLOW_REF: build, NIXCACHE_GC_WORKFLOW_REF: gc,
    NIXCACHE_REPORT_WORKFLOW_REF: report, NIXCACHE_REPAIR_WORKFLOW_REF: repair } = env;
  const backups = JSON.parse(env.NIXCACHE_BACKUP_WORKFLOW_REFS);
  const sources = JSON.parse(env.NIXCACHE_SOURCE_REFS);
  assert.ok(Array.isArray(sources) && sources.every(ref => /^refs\/heads\/[^\s]+$/.test(ref)));
  assert.ok(Array.isArray(backups) && backups.length && !backups.includes(build) && !backups.includes(report));
  assert.ok(!backups.includes(repair));
  assert.equal(new Set([build, gc, report, repair]).size, 4);
  for (const ref of [build, gc, report, repair, ...backups]) {
    assert.match(ref, /^[\w.-]+\/[\w.-]+\/\.github\/workflows\/[\w.-]+\.ya?ml@refs\/heads\/[^\s]+$/);
  }
  return Object.fromEntries(['NIXCACHE_PUBLIC_KEY', 'NIXCACHE_REPO', 'NIXCACHE_WORKFLOW_REF',
    'NIXCACHE_GC_WORKFLOW_REF', 'NIXCACHE_BACKUP_WORKFLOW_REFS', 'NIXCACHE_REPORT_WORKFLOW_REF',
    'NIXCACHE_SOURCE_REFS', 'NIXCACHE_REPAIR_WORKFLOW_REF'].map(key => [key, env[key]]));
}

// 不把工作流凭据、测试 JWKS、用户的开发设置或 cf 日志传给其他步骤。
export function cf(args, env) {
  return execFileSync(resolve(source, 'node_modules/.bin/cf'), args, {
    cwd: source, env: { PATH: process.env.PATH, HOME: process.env.RUNNER_TEMP,
      TMPDIR: process.env.TMPDIR, CI: 'true', CF_SEND_TELEMETRY: 'false', ...env },
    stdio: ['ignore', 'pipe', 'pipe'], encoding: 'utf8',
  });
}
