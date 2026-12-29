import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { readFileSync, readdirSync } from 'node:fs';
import test from 'node:test';

function check(settings, action = 'init') {
  return spawnSync('bash', ['actions/check-ghcr.sh'], {
    encoding: 'utf8', env: { PATH: process.env.PATH, CACHE_REPO: 'Owner/nix-cache',
      GITHUB_ACTION_PATH: 'actions/' + action, ...settings },
  });
}

test('所有复合 Action 在第一步拒绝多余输入，检查下标与声明总数一致', () => {
  for (const item of readdirSync('actions', { withFileTypes: true }).filter(d => d.isDirectory())) {
    const yaml = readFileSync('actions/' + item.name + '/action.yml', 'utf8');
    const block = yaml.split(/^inputs:\s*$/m)[1]?.split(/^\S/m)[0] ?? '';
    const count = [...block.matchAll(/^  [\w-]+:/gm)].length;
    // Runner 会把未指定的声明也填入 inputs。先将通配结果转回数组，
    // 再将第一个越界值编码为 JSON，以区分 null 和空字符串。
    const first = yaml.split('  steps:\n')[1].split('\n    - ')[1];
    const expression = "toJSON(fromJSON(toJSON(inputs.*))[" + count + "]) != 'null'";
    assert.ok(first.includes(expression), item.name);
    assert.match(first, /exit 1/, item.name);
    if (item.name !== 'install') {
      assert.match(yaml.split('install.sh')[0], /id: config\n[\s\S]*check-ghcr\.sh/, item.name);
      // 校验前就失败时不能读取本次任务中其他步骤留下的报告和诊断。
      for (const condition of yaml.match(/if: (?:always|failure)\(\).*/g) ?? []) {
        assert.match(condition, /&& steps\.config\.outcome == 'success'/, item.name);
      }
    }
  }
});

test('拒绝有歧义的注册表和仓库目标', () => {
  assert.equal(check({}).status, 0);
  for (const settings of [
    { NIXCACHE_REGISTRY: 'other.example' }, { NIXCACHE_REGISTRY_KIND: '' },
    { CACHE_REPO: 'owner/repo/nix-cache' }, { CACHE_REPO: 'team/..' }, { CACHE_REPO: 'team/' },
  ]) assert.equal(check(settings).status, 1);
});

test('独立初始化只调用 init，按需保存每次尝试的计量', () => {
  const action = readFileSync('actions/init/action.yml', 'utf8');
  assert.doesNotMatch(action, /signing-key|nixcache capture|install-nix-action/);
  assert.match(action, /NIXCACHE_REPO: .*inputs.repo/);
  assert.match(action, /GITHUB_TOKEN: .*inputs.github-token/);
  assert.match(action, /if: always\(\).*inputs.metrics[\s\S]*nixcache-upload-prepare-attempt-.*github.run_attempt[\s\S]*path: .*\/nixcache-init\.jsonl/);
  const command = action.split('      run: |\n')[2].split('\n    - name:')[0];
  for (const metrics of ['true','false']) {
    const result = spawnSync('bash', ['-e', '-c', 'nixcache() { echo "$*|${NIXCACHE_UPLOAD_JOURNAL-}"; }\n' + command], {
      env: { PATH: process.env.PATH, METRICS: metrics, RUNNER_TEMP: '/runner temp' }, encoding: 'utf8',
    });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout.trim(), metrics === 'true' ? 'init|/runner temp/nixcache-init.jsonl' : 'init|');
  }
});

test('在写入或删除前拒绝会改变操作范围的环境配置', () => {
  assert.equal(check({ NIXCACHE_STRICT: 'true' }).status, 0);
  for (const key of ['NIXCACHE_GC_POLICY', 'NIXCACHE_STRICT', 'NIXCACHE_DELETE_BLOBS', 'NIXCACHE_FILTER_ALL', 'NIXCACHE_PURGE_ALL']) {
    assert.equal(check({ [key]: 'true' }, 'gc').status, 1);
  }
  assert.equal(check({ NIXCACHE_TARGET_TAG: '' }, 'finish').status, 1);
});

test('GC Action 权限探测与试运行互斥', () => {
  const yaml = readFileSync('actions/gc/action.yml', 'utf8');
  for (const name of ['retention-days', 'snapshot-retention-days']) {
    assert.match(yaml, new RegExp('^  ' + name + ':\\n    description: .*\\n    required: true$', 'm'));
  }
  assert.match(yaml, /NIXCACHE_PUBLIC_KEY: .*inputs.public-key/);
  assert.match(yaml, /deletedSnapshots/);
  const command = yaml.split('    - name: Run Garbage Collection\n')[1]
    .split('\n    - name:')[0].split('      run: |\n')[1];
  function run(checkPermissions, dryRun, days = '1', snapshots = '7') {
    return spawnSync('bash', ['-eu', '-c', 'bash() { shift 3; echo "called $*"; }\n' + command], {
      encoding: 'utf8',
      env: {
        PATH: process.env.PATH, GITHUB_ACTION_PATH: 'actions/gc', METRICS: 'false', NIXCACHE_METADATA_CACHE_DIR: '.',
        RUNNER_TEMP: process.env.TMPDIR || "/tmp", GITHUB_OUTPUT: "/dev/null", NIXCACHE_MAX_DELETIONS: '100', PATH_DAYS: days, SNAPSHOT_DAYS: snapshots,
        NIXCACHE_CHECK_PERMISSIONS: checkPermissions, DRY_RUN_INPUT: dryRun,
      },
    });
  }
  const probe = run('true', 'false', '', '');
  for (const [days, snapshots] of [['', '3'], ['2', ''], ['0', '3'], ['3', '-1'], ['two', '3']]) {
    for (const dry of ['true', 'false']) {
      const result = run('false', dry, days, snapshots);
      assert.equal(result.status, 1);
      assert.doesNotMatch(result.stdout, /called gc/);
    }
  }
  assert.equal(probe.status, 0);
  assert.match(probe.stdout, /^called gc --max-deletions .* --check-permissions\n$/);
  for (const [check, dry] of [['true', 'true'], ['typo', 'false'], ['false', 'typo']]) {
    const invalid = run(check, dry);
    assert.equal(invalid.status, 1);
    assert.doesNotMatch(invalid.stdout, /called gc/);
  }
  for (const dry of ['true', 'false']) {
    const result = run('false', dry);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /called gc --max-deletions 100 --retention-days 1 --snapshot-retention-days 7 /);
    assert.equal(result.stdout.includes('--dry-run'), dry === 'true');
  }
});

test('手动查询与存储盘点只使用 GHCR 只读身份', () => {
  const yaml = readFileSync('.github/workflows/list-cache.yml', 'utf8');
  assert.match(yaml, /packages: read/);
  assert.match(yaml, /GITHUB_TOKEN: .*github.token/);
  assert.doesNotMatch(yaml, /id-token/);
  const report = readFileSync('actions/report/action.yml', 'utf8');
  const inventory = report.split('        KIND: ')[1].split('inventory)')[0];
  assert.match(inventory, /NIXCACHE_PUBLIC_KEY: .*inputs.public-key/);
  assert.match(inventory, /NIXCACHE_REQUIRE_PRIVATE: 'true'/);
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
