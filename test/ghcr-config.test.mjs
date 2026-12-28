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
  for (const action of ['init', 'capture', 'gc', 'finish', 'proxy', 'report', 'verify']) {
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

test('独立初始化只调用 init，按需保存每次尝试的计量', () => {
  const action = readFileSync('actions/init/action.yml', 'utf8');
  assert.doesNotMatch(action, /signing-key|nixcache capture|install-nix-action/);
  assert.match(action, /NIXCACHE_REPO: .*inputs.repo/);
  assert.match(action, /GITHUB_TOKEN: .*inputs.github-token/);
  assert.match(action, /if: always\(\).*inputs.metrics[\s\S]*nixcache-upload-prepare-attempt-.*github.run_attempt[\s\S]*path: .*\/nixcache-init\.jsonl/);
  const command = action.split('      run: |\n')[1].split('\n    - name:')[0];
  for (const metrics of ['true','false']) {
    const result = spawnSync('bash', ['-e', '-c', 'nixcache() { echo "$*|${NIXCACHE_UPLOAD_JOURNAL-}"; }\n' + command], {
      env: { PATH: process.env.PATH, METRICS: metrics, RUNNER_TEMP: '/runner temp' }, encoding: 'utf8',
    });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout.trim(), metrics === 'true' ? 'init|/runner temp/nixcache-init.jsonl' : 'init|');
  }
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
  assert.match(yaml, /retention-days:\n(?:.*\n)*?    default: '3'/);
  assert.match(yaml, /NIXCACHE_PUBLIC_KEY: .*inputs.public-key/);
  assert.match(yaml, /deletedSnapshots/);
  const command = yaml.split('    - name: Run Garbage Collection\n')[1]
    .split('\n    - name:')[0].split('      run: |\n')[1];
  function run(checkPermissions, dryRun) {
    return spawnSync('bash', ['-eu', '-c', 'bash() { shift 3; echo "called $*"; }\n' + command], {
      encoding: 'utf8',
      env: {
        PATH: process.env.PATH, GITHUB_ACTION_PATH: 'actions/gc', METRICS: 'false', NIXCACHE_METADATA_CACHE_DIR: '.',
        RUNNER_TEMP: process.env.TMPDIR || "/tmp", GITHUB_OUTPUT: "/dev/null", NIXCACHE_MAX_DELETIONS: '100', NIXCACHE_RETENTION_DAYS: '3',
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

test('发布前拒绝已移除的目标标签，避免意外覆盖全局索引', () => {
  const yaml = readFileSync('actions/finish/action.yml', 'utf8');
  assert.match(yaml, /REMOVED_TARGET_TAG: .*inputs.target-tag/);
  assert.equal(check({ REMOVED_TARGET_TAG: '__unset__' }).status, 0);
  assert.equal(check({ REMOVED_TARGET_TAG: 'staging' }).status, 1);
  assert.equal(check({ REMOVED_TARGET_TAG: '__unset__', NIXCACHE_TARGET_TAG: '' }).status, 1);
});

test('手动查询与存储盘点只使用 GHCR 只读身份', () => {
  const yaml = readFileSync('.github/workflows/list-cache.yml', 'utf8');
  assert.match(yaml, /packages: read/);
  assert.match(yaml, /GITHUB_TOKEN: .*github.token/);
  assert.doesNotMatch(yaml, /id-token|NIXCACHE_METADATA_URL/);
  const report = readFileSync('actions/report/action.yml', 'utf8');
  const inventory = report.split('        KIND: ')[1].split('inventory)')[0];
  assert.match(inventory, /NIXCACHE_PUBLIC_KEY: .*inputs.public-key/);
  assert.match(inventory, /NIXCACHE_REQUIRE_PRIVATE: 'true'/);
  assert.doesNotMatch(inventory, /NIXCACHE_METADATA_URL/);
});

test('手动查询将筛选表达式按单个参数原样传递', () => {
  const yaml = readFileSync('.github/workflows/list-cache.yml', 'utf8');
  const script = yaml.split('      - name: Execute Query\n')[1].split('        run: |\n')[1];
  assert.doesNotMatch(script, /\$\{\{/);
  const patterns = '*linux* "$HOME" $(echo abc)';
  const result = spawnSync('bash', ['-eu', '-c', 'nixcache() { printf "%s\\n" "$@"; }\n' + script], {
    encoding: 'utf8',
    env: { MODE: 'filter', PATTERNS: patterns, SYSTEM: 'all', LIMIT: '50' },
  });
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(result.stdout.trim().split('\n'), [
    'list', '--limit', '50', '--format', 'summary', '--patterns', patterns,
  ]);
});
