import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const defaults = {
  CACHE_REPO: 'Owner/nix-cache', REMOVED_REGISTRY: '__unset__', REMOVED_REGISTRY_KIND: '__unset__',
};
function check(settings) {
  return spawnSync('bash', ['actions/check-ghcr.sh'], {
    encoding: 'utf8', env: { PATH: process.env.PATH, ...defaults, ...settings },
  });
}

test('在安装工具之前拒绝旧的注册表输入与环境变量', () => {
  for (const action of ['capture', 'gc', 'promote', 'proxy', 'report', 'verify']) {
    const yaml = readFileSync(`actions/${action}/action.yml`, 'utf8');
    const first = yaml.split('  steps:\n')[1].split('\n    - ')[0];
    assert.match(first, /check-ghcr\.sh/, action);
    assert.match(first, /inputs\.registry-kind/, action);
    assert.match(first, /inputs\.registry }}/, action);
    if (action === 'gc') {
      assert.match(first, /inputs\.delete-blobs/, action);
      assert.match(first, /inputs\.strict/, action);
      assert.match(first, /inputs\.policy/, action);
    }
  }
  assert.equal(check({}).status, 0);
  for (const settings of [
    { REMOVED_REGISTRY: 'ghcr.io' }, { REMOVED_REGISTRY_KIND: 'ghcr' },
    { REMOVED_REGISTRY: '' }, { NIXCACHE_REGISTRY: 'other.example' },
    { NIXCACHE_REGISTRY_KIND: '' }, { CACHE_REPO: 'owner/repo/nix-cache' },
    { CACHE_REPO: 'team/..' }, { CACHE_REPO: 'team/' },
  ]) assert.equal(check(settings).status, 1);
});

test('旧清理参数会失败，非清理入口不受影响', () => {
  const cleanup = { REMOVED_POLICY: '__unset__', REMOVED_DELETE_BLOBS: '__unset__', REMOVED_STRICT: '__unset__' };
  assert.equal(check(cleanup).status, 0);
  assert.equal(check({ NIXCACHE_STRICT: 'true' }).status, 0);
  for (const key of ['REMOVED_POLICY', 'NIXCACHE_GC_POLICY', 'REMOVED_DELETE_BLOBS', 'REMOVED_STRICT', 'NIXCACHE_STRICT', 'NIXCACHE_DELETE_BLOBS']) {
    assert.equal(check({ ...cleanup, [key]: 'true' }).status, 1);
  }
});

test('GC Action 权限探测与试运行互斥', () => {
  const yaml = readFileSync('actions/gc/action.yml', 'utf8');
  const command = yaml.split('    - name: Run Garbage Collection\n')[1]
    .split('\n    - name:')[0].split('      run: |\n')[1];
  function run(checkPermissions, dryRun) {
    return spawnSync('bash', ['-eu', '-c', 'nixcache() { echo "called $*"; }\n' + command], {
      encoding: 'utf8',
      env: {
        PATH: process.env.PATH, METRICS: 'false', NIXCACHE_METADATA_CACHE_DIR: '.',
        RUNNER_TEMP: process.env.TMPDIR || "/tmp", GITHUB_OUTPUT: "/dev/null", NIXCACHE_MAX_DELETIONS: '100', NIXCACHE_RETENTION_DAYS: '30',
        NIXCACHE_CHECK_PERMISSIONS: checkPermissions, DRY_RUN_INPUT: dryRun,
      },
    });
  }
  const probe = run('true', 'false');
  assert.equal(probe.status, 0);
  assert.match(probe.stdout, /^called gc --max-deletions .* --check-permissions\n$/);
  for (const [check, dry] of [['true', 'true'], ['typo', 'false'], ['false', 'typo']]) {
    const invalid = run(check, dry);
    assert.equal(invalid.status, 1);
    assert.doesNotMatch(invalid.stdout, /called gc/);
  }
  assert.match(run('false', 'true').stdout, /^called gc --max-deletions .* --dry-run\n$/);
});
