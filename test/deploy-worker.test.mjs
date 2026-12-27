// 只替换 Cloudflare 和 cf 的外部边界。真实 cf 构建与本地迁移见 worker-preflight.mjs。
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'deployment-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const source = join(root, 'crates/nixcache-worker');
  cpSync('actions/worker', join(root, 'actions/worker'), { recursive: true });
  cpSync('crates/nixcache-worker/migrations', join(source, 'migrations'), { recursive: true });
  mkdirSync(join(source, 'node_modules/.bin'), { recursive: true });
  const ref = name => 'example/ci/.github/workflows/' + name + '.yml@refs/heads/main';
  const env = { PATH: process.env.PATH, RUNNER_TEMP: root, GITHUB_OUTPUT: join(root, 'output'),
    GITHUB_REF: 'refs/heads/main', GITHUB_EVENT_NAME: 'workflow_dispatch', GITHUB_REPOSITORY: 'example/ci',
    GITHUB_WORKFLOW_REF: ref('deploy'), GITHUB_RUN_ID: '32', GITHUB_RUN_ATTEMPT: '1',
    NIXCACHE_D1_ID: '00000000-0000-4000-8000-000000000001', NIXCACHE_REPO: 'example/cache',
    NIXCACHE_METADATA_URL: 'https://nixcache-metadata.example.workers.dev',
    NIXCACHE_PUBLIC_KEY: 'test-1:' + Buffer.alloc(32).toString('base64'),
    NIXCACHE_WORKFLOW_REF: ref('build'), NIXCACHE_GC_WORKFLOW_REF: ref('gc'),
    NIXCACHE_REPAIR_WORKFLOW_REF: ref('repair'),
    NIXCACHE_REPORT_WORKFLOW_REF: ref('report'), NIXCACHE_SOURCE_REFS: '[]',
    NIXCACHE_BACKUP_WORKFLOW_REFS: JSON.stringify([ref('gc'), ref('backup'), ref('deploy')]),
    CLOUDFLARE_ACCOUNT_ID: 'a'.repeat(32), CLOUDFLARE_API_TOKEN: 'private-test-token' };
  const state = join(root, 'state');
  const log = join(root, 'changes');
  writeFileSync(join(source, 'node_modules/.bin/cf'), `#!/usr/bin/env node
const { readFileSync, appendFileSync, existsSync } = require('node:fs');
const mode = readFileSync(process.env.HOME + '/state', 'utf8');
const args = process.argv.slice(2);
const task = args.slice(0,3).join(' ');
const sql = args.at(-1);
const changes = process.env.HOME + '/changes';
if (task === 'workers get nixcache-metadata') {
  console.log(JSON.stringify({name:'nixcache-metadata',modified_on:'2026-10-05T00:00:00Z',logpush:false,tail_consumers:[],
    observability:{enabled:true,redact_query_string:mode!=='leak',
      logs:{enabled:true,head_sampling_rate:1,invocation_logs:true,persist:true},
      traces:{enabled:true,head_sampling_rate:mode==='rate'?1:0.1,persist:true,destinations:mode==='external'?['private-test-token']:[]}}}));
} else if (task === 'workers secrets list') {
  console.log(JSON.stringify(mode === 'maintenance' ? [{name:'NIXCACHE_MAINTENANCE'}] : []));
} else if (args[1] === 'query') {
  if (mode === 'denied') process.exit(1);
  const tables = mode === 'dirty' ? [{ name:'existing' }] : [];
  const ready = mode === 'recovering' ? 0 : 1;
  console.log(JSON.stringify([{success:true, results: sql.includes('sqlite_schema') ? tables : [{ready}]}]));
} else if (task === 'd1 migrations list') {
  console.log(mode === 'pending' ? '[{"Name":"pending.sql"}]' : '[]');
} else if (task === 'd1 migrations apply') {
  if (mode === 'forbidden') process.exit(1);
  appendFileSync(changes, 'migrated\\n');
} else if (args[0] === 'deploy' && args.includes('--no-provision') && args.includes('--prebuilt')) {
  appendFileSync(changes, 'deployed\\n');
} else process.exit(1);
`, { mode: 0o755 });
  writeFileSync(join(root, 'cloud.mjs'), `
    import { existsSync, readFileSync } from 'node:fs';
    globalThis.fetch = async (url, options) => {
      const env = process.env;
      const mode = readFileSync(env.RUNNER_TEMP + '/state','utf8');
      if (url === 'https://api.github.com/repos/example/ci/actions/artifacts/13') {
        return Response.json({ id:13, expired:false, size_in_bytes:100, name:'nixcache-backup-attempt-1', workflow_run:{id:32} });
      }
      const name = 'nixcache-metadata';
      const changes = env.RUNNER_TEMP + '/changes';
      const first = ['fresh','dirty'].includes(mode) && (!existsSync(changes) || !readFileSync(changes,'utf8').includes('deployed'));
      const deployed = existsSync(changes) && readFileSync(changes,'utf8').includes('deployed');
      const missing = (mode === 'legacy' && !deployed) || mode === 'unchanged' ? 'NIXCACHE_REPAIR_WORKFLOW_REF'
        : mode === 'missing' ? 'NIXCACHE_REPORT_WORKFLOW_REF' : '';
      const result = {
        '/workers/subdomain': { subdomain: 'example' },
        ['/d1/database/' + env.NIXCACHE_D1_ID]: { name, uuid: env.NIXCACHE_D1_ID },
        '/workers/scripts': first ? [] : [{ id: name }],
        ['/workers/scripts/' + name + '/subdomain']: { enabled:true, previews_enabled:false },
        ['/workers/scripts/' + name + '/bindings']: [
          {type:'d1',name:'DB',id: mode === 'wrong' ? 'another' : env.NIXCACHE_D1_ID},
          ...Object.entries(env).filter(([key]) => key.startsWith('NIXCACHE_') && key !== missing &&
             !['NIXCACHE_D1_ID','NIXCACHE_METADATA_URL'].includes(key)).map(([name,text]) => ({type:'plain_text',name,text: mode === 'different' && name === 'NIXCACHE_REPAIR_WORKFLOW_REF' ? 'wrong' : text})),
        ],
      }[String(url).split(env.CLOUDFLARE_ACCOUNT_ID)[1]];
      if (!result || options.headers.Authorization !== 'Bearer private-test-token') throw Error('private-test-token');
      return Response.json({ success: true, result });
    };
  `);
  function run(operation, mode, extra = {}) {
    writeFileSync(state, mode);
    const result = spawnSync(process.execPath, ['--import','./cloud.mjs','actions/worker/remote.mjs',operation],
      { cwd: root, env: { ...env, ...extra, HOME: root }, encoding: 'utf8' });
    assert.doesNotMatch(result.stdout + result.stderr, /private-test-token|test-1:|00000000-0000|example\/cache/);
    return result;
  }
  mkdirSync(join(source,'node_modules/cf/dist'), {recursive:true});
  writeFileSync(join(source,'node_modules/cf/dist/raw-fetch-1dbac3fb.mjs'), `
    export const n = path => fetch('https://api.cloudflare.com/client/v4' + path,
        { headers: { Authorization:'Bearer private-test-token' } });
  `);
  return { run, output: () => readFileSync(env.GITHUB_OUTPUT,'utf8'),
    changes: () => existsSync(log) ? readFileSync(log,'utf8') : '' };
}

test('空库预检只读，非空无 Worker、错库、维护或权限不明必须停止', t => {
  const f = fixture(t);
  for (const mode of ['dirty','wrong','maintenance','recovering','denied']) {
    assert.notEqual(f.run('inspect', mode).status, 0, mode);
  }
  const result = f.run('inspect', 'fresh');
  assert.equal(result.status, 0, result.stderr);
  assert.match(f.output(), /^fresh=true$/m);
  assert.equal(f.changes(), '');
});

test('已有库必须取得同次尝试的备份再迁移，维护或错目标阻止写入', t => {
  const f = fixture(t);
  assert.equal(f.run('inspect', 'existing').status, 0);
  assert.match(f.output(), /^fresh=false$/m);
  const env = { EXPECTED_FRESH: 'false', GITHUB_TOKEN: 'private-test-token' };
  for (const backup of ['', '12']) assert.notEqual(f.run('deploy', 'existing', { ...env, BACKUP_ID: backup }).status, 0);
  const saved = { ...env, BACKUP_ID: '13' };
  for (const mode of ['wrong','maintenance','recovering','forbidden','fresh']) {
    assert.notEqual(f.run('deploy', mode, saved).status, 0);
  }
  assert.equal(f.changes(), '');
  const result = f.run('deploy', 'existing', saved);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(f.changes(), 'migrated\ndeployed\n');
});

test('首次迁移后 Worker 仍须不存在，部署失败时禁止带着未应用的迁移继续', t => {
  const f = fixture(t);
  const result = f.run('deploy', 'fresh', { EXPECTED_FRESH: 'true' });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(f.changes(), 'migrated\ndeployed\n');
  const other = fixture(t);
  assert.notEqual(other.run('deploy','pending', {
    EXPECTED_FRESH: 'false', BACKUP_ID: '13', GITHUB_TOKEN: 'private-test-token',
  }).status, 0);
  assert.equal(other.changes(), 'migrated\n');
});

test('部署凭据只用于预检通过后的远端步骤，备份提供本轮附件编号', () => {
  const action = readFileSync('actions/worker/action.yml', 'utf8');
  const [local, remote] = action.split('      id: remote');
  assert.match(local, /install\.mjs[\s\S]*npm ci[\s\S]*preflight\.mjs/);
  assert.doesNotMatch(local, /CLOUDFLARE_|github\.token|inputs\.api-token/);
  assert.match(remote, /CLOUDFLARE_API_TOKEN: .*inputs.api-token[\s\S]*remote\.mjs/);
  assert.match(remote, /BACKUP_ID: .*inputs.backup-id/);
  assert.match(readFileSync('actions/backup/action.yml', 'utf8'), /steps\.upload\.outputs\.artifact-id/);
});

test('本机部署沿用相同的空库、备份和维护条件，Actions 不能进入本机模式', t => {
  const f = fixture(t);
  const env = { GITHUB_ACTIONS: '', GITHUB_EVENT_NAME: '', HOME: '', CLOUDFLARE_API_TOKEN: '', EXPECTED_FRESH: 'true' };
  assert.notEqual(f.run('admin-deploy', 'fresh', { ...env, GITHUB_ACTIONS:'true' }).status, 0);
  assert.notEqual(f.run('admin-deploy', 'maintenance', env).status, 0);
  assert.notEqual(f.run('admin-deploy', 'existing', { ...env, EXPECTED_FRESH:'false' }).status, 0);
  assert.equal(f.changes(), '');
  assert.equal(f.run('admin-inspect', 'fresh', env).status, 0);
  assert.equal(f.run('admin-deploy', 'fresh', env).status, 0);
  assert.equal(f.changes(), 'migrated\ndeployed\n');
});

test('本机管理员入口也要核对发行包并执行真实的本地预检', () => {
  const local = readFileSync('actions/worker/admin.sh', 'utf8');
  assert.match(local, /GITHUB_ACTIONS/);
  assert.match(local, /install\.mjs[\s\S]+npm ci[\s\S]+preflight\.mjs[\s\S]+remote\.mjs/);
  assert.doesNotMatch(local, /d1 create|auth token|NIXCACHE_MAINTENANCE/);
});

test('部署后回读日志和追踪，采样率、隐私或去向错误都不能宣告成功',t=>{
  const args={EXPECTED_FRESH:'false',BACKUP_ID:'13',GITHUB_TOKEN:'private-test-token'};
  for (const mode of ['leak','rate','external']) {
    const result=fixture(t).run('deploy',mode,args);
    assert.notEqual(result.status,0,mode);
    assert.match(result.stderr,/观测/);
  }
  const result=fixture(t).run('deploy','existing',args);
  assert.match(result.stdout,/production.*100%.*10%/);
});

test('只有旧服务缺少修复绑定可经同轮备份升级，部署后必须完整回读', t => {
  const f = fixture(t);
  const saved = { EXPECTED_FRESH: 'false', BACKUP_ID: '13', GITHUB_TOKEN: 'private-test-token' };
  for (const mode of ['different', 'missing']) assert.notEqual(f.run('inspect', mode).status, 0);
  for (const role of ['build', 'gc', 'report', 'deploy', 'backup']) {
    const ref = 'example/ci/.github/workflows/' + role + '.yml@refs/heads/main';
    assert.notEqual(f.run('inspect','fresh',{ NIXCACHE_REPAIR_WORKFLOW_REF: ref }).status, 0);
  }
  assert.equal(f.run('inspect','legacy').status, 0);
  assert.notEqual(f.run('deploy','legacy',{ ...saved, BACKUP_ID:'' }).status, 0);
  assert.equal(f.changes(), '');
  assert.equal(f.run('deploy','legacy',saved).status, 0);
  assert.equal(f.changes(), 'migrated\ndeployed\n');
  assert.notEqual(f.run('deploy','unchanged',saved).status, 0);
});
