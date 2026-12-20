import assert from 'node:assert/strict';
import test from 'node:test';
import { obsoleteCaches, prune } from '../scripts/prune-cargo-cache.mjs';

const ref = 'refs/heads/ci/check';
const unit = 'cargo-X64-unit-2026112520dd';
const old = 'cargo-X64-unit-202610189abc';
const arm = 'cargo-ARM64-release-2026112520dd-abc123';

function cache(id, key, branch = ref) {
  return { id, key, ref: branch, size_in_bytes: 100, created_at: new Date(id * 1000).toISOString() };
}

function obsolete(...entries) {
  return obsoleteCaches(entries, ref, '50', '2');
}

test('只在本分支同一组有新缓存时清理旧版本，包括旧工具链和重跑前的缓存', () => {
  assert.deepEqual(obsolete(
    cache(1, `${old}-48-1`),
    cache(2, `${unit}-50-1`),
    cache(3, `${unit}-49-1`, 'refs/heads/main'),
    cache(4, `${arm}-49-1`),
    cache(5, 'cargo-X64-lint-2026112520dd-49-1'),
    cache(6, `${unit}-50-2`),
    cache(7, 'cargo-X64-release-2026112520dd-abc123-50-2'),
  ), [1, 2]);
});

test('未保存、空缓存、回退命中 main 或只保存了其他任务时均保留旧缓存', () => {
  const previous = cache(1, `${unit}-42-1`);
  assert.deepEqual(obsolete(previous), []);
  assert.deepEqual(obsolete(previous, { ...cache(2, `${unit}-50-2`), size_in_bytes: 0 }), []);
  assert.deepEqual(obsolete(previous, cache(3, `${unit}-50-2`, 'refs/heads/main')), []);
  assert.deepEqual(obsolete(previous, cache(4, 'cargo-download-50-2')), []);
});

test('并发运行的较新版本和稍后才完成的旧运行都不会被删除', () => {
  assert.deepEqual(obsolete(
    cache(1, `${arm}-51-1`),
    cache(2, `${arm}-50-3`),
    cache(3, `${arm}-50-2`),
    cache(4, `${arm}-49-1`),
  ), []);
});

test('换用新构建输入后清理本组旧缓存，不匹配其他工具、实验键或缺失工具链标识的键', () => {
  assert.deepEqual(obsolete(
    cache(1, 'cargo-X64-worker-2026112520dd-worker-build-0.8.0-40-1'),
    cache(2, 'cargo-X64-worker-2026112520dd-worker-build-0.9.0-50-2'),
    cache(3, 'cargo-ARM64-release-2026112520dd-112233-42-1'),
    cache(4, 'cargo-ARM64-release-42-1'),
    cache(5, 'cargo-download-experiment-42-1'),
    cache(6, 'cargo-download-50-2'),
    cache(7, `${arm}-50-2`),
  ), [1, 3]);
});

test('按完整 ref 读取所有分页，只按缓存 ID 删除，下载缓存和编译缓存互不影响', () => {
  const calls = [];
  const pages = [
    { actions_caches: [cache(1, 'cargo-download-49-1'), cache(2, `${unit}-49-1`)] },
    { actions_caches: [cache(3, 'cargo-download-50-2'), cache(4, 'cargo-download-49-1', ref + '-other')] },
  ];
  const env = { GITHUB_EVENT_NAME: 'workflow_dispatch', GITHUB_REF: ref, GITHUB_RUN_ID: '50', GITHUB_RUN_ATTEMPT: '2' };
  prune(env, (...args) => { calls.push(args); return JSON.stringify(pages); });
  assert.equal(calls.length, 2);
  assert.ok(calls[0].includes('--paginate'));
  assert.ok(calls[0].includes(`ref=${ref}`));
  assert.deepEqual(calls[1], ['--method', 'DELETE', 'repos/{owner}/{repo}/actions/caches/1']);
});

test('普通 PR、标签和非分支事件不会访问删除 API', () => {
  for (const [event, branch] of [['pull_request', ref], ['push', 'refs/tags/v1'], ['workflow_run', ref]]) {
    prune({ GITHUB_EVENT_NAME: event, GITHUB_REF: branch }, () => assert.fail('不应访问缓存 API'));
  }
});
