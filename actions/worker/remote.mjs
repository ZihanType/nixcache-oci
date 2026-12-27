// 仅部署作业使用。只读预检与写入前都要独立复核账号、认证范围、维护标记和实际绑定。
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { appendFileSync } from 'node:fs';
import { bindings, cf, name } from './config.mjs';

const env = process.env;
const operation = process.argv[2];
const admin = ['admin-inspect', 'admin-deploy'].includes(operation);
const credentials = {
  CLOUDFLARE_ACCOUNT_ID: env.CLOUDFLARE_ACCOUNT_ID,
  ...(admin ? { HOME: env.HOME, XDG_CONFIG_HOME: env.XDG_CONFIG_HOME }
    : { CLOUDFLARE_API_TOKEN: env.CLOUDFLARE_API_TOKEN }),
};
const id = env.NIXCACHE_D1_ID;
const script = '/workers/scripts/' + name;
let step = '核对部署身份';

// 单次控制面只读请求最多等待 30 秒。超时后须重新预检。
const timeout = 30_000;

async function read(path) {
  const uri = '/accounts/' + env.CLOUDFLARE_ACCOUNT_ID + path;
  // cf 1.2.0 未为域名和脚本绑定提供独立子命令。本机直接复用锁定版本的只读请求，
  // 登录和续期均由 cf 处理，不导出 OAuth 凭据。升级 cf 时须一并复验此适配。
  const response = admin ? await adminRead(uri) : await fetch('https://api.cloudflare.com/client/v4' + uri, {
    headers: { Authorization: 'Bearer ' + env.CLOUDFLARE_API_TOKEN }, redirect: 'error',
    signal: AbortSignal.timeout(timeout),
  });
  assert.ok(response.ok);
  const body = await response.json();
  assert.equal(body.success, true);
  assert.ok(!body.result_info?.total_pages || body.result_info.total_pages === 1);
  return body.result;
}

async function adminRead(uri) {
  const { n: read } = await import('../../crates/nixcache-worker/node_modules/cf/dist/raw-fetch-1dbac3fb.mjs');
  return read(uri, { method: 'GET', timeoutMs: timeout });
}

function query(sql) {
  const rows = JSON.parse(cf(['d1', 'query', id, '--sql', sql], credentials));
  assert.equal(rows.length, 1);
  assert.equal(rows[0].success, true);
  return rows[0].results;
}

async function inspect(text, initialized = false, deployed = false) {
  step = '核对账号、域名与独立数据库';
  const database = await read('/d1/database/' + id);
  assert.equal(database.name, name);
  assert.equal(database.uuid, id);
  const account = await read('/workers/subdomain');
  assert.equal(env.NIXCACHE_METADATA_URL, `https://${name}.${account.subdomain}.workers.dev`);
  const scripts = await read('/workers/scripts');
  assert.ok(scripts.every(row => typeof row.id === 'string'));
  if (!scripts.some(row => row.id === name)) {
    if (initialized) {
      step = '复核新库迁移和维护状态';
      assert.deepEqual(query('SELECT session IS NULL AS ready FROM recovery WHERE singleton = 1'), [{ ready: 1 }]);
      return true;
    }
    step = '确认新数据库没有既有缓存';
    // D1 自动创建内部表。禁止对已有应用表的孤立数据库跳过备份。
    assert.deepEqual(query("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*' AND name NOT GLOB '_cf_*'"), []);
    return true;
  }

  step = '排除正在进行的维护及恢复';
  // 正式 Worker 不接受秘密绑定。拒绝空值、未知秘密或不完整结果。
  assert.deepEqual(JSON.parse(cf(['workers', 'secrets', 'list', '--worker', name], credentials)), []);
  assert.deepEqual(query('SELECT session IS NULL AS ready FROM recovery WHERE singleton = 1'), [{ ready: 1 }]);

  step = '复核现有 Worker 域名和资源绑定';
  const status = await read(script + '/subdomain');
  assert.equal(status.enabled, true);
  assert.equal(status.previews_enabled, false);
  const actual = await read(script + '/bindings');
  const binding = key => {
    const matches = actual.filter(item => item.name === key);
    assert.equal(matches.length, 1);
    return matches[0];
  };
  assert.equal(binding('DB').type, 'd1');
  assert.equal(binding('DB').id, id);
  // 旧版本只能缺少新增的修复绑定。已存在的值、类型和其余绑定不得变化，部署后逐项回读。
  const expected = { ...text };
  if (!deployed && !actual.some(item => item.name === 'NIXCACHE_REPAIR_WORKFLOW_REF')) {
    delete expected.NIXCACHE_REPAIR_WORKFLOW_REF;
  }
  assert.equal(actual.length, Object.keys(expected).length + 1);
  for (const [key, value] of Object.entries(expected)) {
    assert.equal(binding(key).type, 'plain_text');
    assert.equal(binding(key).text, value);
  }
  return false;
}

async function requireBackup() {
  step = '核对已上传的同轮次备份';
  assert.match(env.BACKUP_ID, /^[1-9]\d*$/);
  assert.match(env.GITHUB_REPOSITORY, /^[\w.-]+\/[\w.-]+$/);
  const path = `repos/${env.GITHUB_REPOSITORY}/actions/artifacts/${env.BACKUP_ID}`;
  const artifact = admin ? readManualBackup(path) : await readJobBackup(path);
  assert.equal(String(artifact.id), env.BACKUP_ID);
  assert.equal(String(artifact.workflow_run.id), env.GITHUB_RUN_ID);
  assert.equal(artifact.name, 'nixcache-backup-attempt-' + env.GITHUB_RUN_ATTEMPT);
  assert.equal(artifact.expired, false);
  assert.ok(artifact.size_in_bytes > 0);
}

function readManualBackup(path) {
  assert.match(env.GITHUB_RUN_ID, /^[1-9]\d*$/);
  const api = route => JSON.parse(execFileSync('gh', ['api', route], {
    encoding: 'utf8', timeout, stdio: ['ignore', 'pipe', 'pipe'],
  }));
  const run = api(`repos/${env.GITHUB_REPOSITORY}/actions/runs/${env.GITHUB_RUN_ID}`);
  assert.equal(run.event, 'workflow_dispatch');
  assert.equal(run.conclusion, 'success');
  assert.equal(run.head_branch, 'main');
  assert.equal(String(run.run_attempt), env.GITHUB_RUN_ATTEMPT);
  const ref = `${env.GITHUB_REPOSITORY}/${run.path}@refs/heads/main`;
  assert.ok(JSON.parse(env.NIXCACHE_BACKUP_WORKFLOW_REFS).includes(ref));
  // 手动停写并排空后新建备份，最多允许一小时完成部署。
  const age = Date.now() - Date.parse(run.run_started_at);
  assert.ok(age >= 0 && age <= 60 * 60 * 1000);
  return api(path);
}

async function readJobBackup(path) {
  const url = 'https://api.github.com/' + path;
  const response = await fetch(url, {
    headers: { Authorization: 'Bearer ' + env.GITHUB_TOKEN },
    signal: AbortSignal.timeout(timeout), redirect: 'error',
  });
  assert.ok(response.ok);
  return response.json();
}

async function deploy(text, fresh) {
  assert.equal(String(fresh), env.EXPECTED_FRESH);
  if (!fresh) await requireBackup();
  step = '应用并复查 D1 迁移';
  const migrate = cmd => cf(['d1', 'migrations', cmd, id, '--dir', 'migrations'], credentials);
  migrate('apply');
  assert.deepEqual(JSON.parse(migrate('list')), []);
  // 没有待迁移项时也要确认写权限。这条命令不修改任何记录。
  query('UPDATE recovery SET opened_at = opened_at WHERE 0');
  assert.equal(await inspect(text, fresh), fresh);
  step = '部署预构建产物';
  cf(['deploy', '--prebuilt', '--no-provision'], credentials);
  assert.equal(await inspect(text, false, true), false);
  step = '回读 Worker 观测采样、隐私和去向';
  const worker = JSON.parse(cf(['workers', 'get', name], credentials));
  assert.equal(worker.name, name);
  assert.equal(worker.logpush, false);
  assert.deepEqual(worker.tail_consumers ?? [], []);
  const { enabled, redact_query_string, logs, traces } = worker.observability;
  assert.equal(enabled, true);
  assert.equal(redact_query_string, true);
  assert.equal(logs.invocation_logs, true);
  // 与正式部署配置一致。采样变更须更新检查和核对记录，保留目标、时间和实际采样率。
  for (const [stream, rate] of [[logs, 1], [traces, 0.1]]) {
    assert.equal(stream.enabled, true);
    assert.equal(stream.head_sampling_rate, rate);
    assert.equal(stream.persist, true);
    assert.deepEqual(stream.destinations ?? [], []);
  }
  console.log('production · '+new Date().toISOString()+' 回读 Logs 100%，Traces 10%，隐藏查询参数，仅在 Cloudflare 保存。');
  console.log('迁移完成，已复核线上 Worker 域名及全部绑定');
}

try {
  const text = bindings(env);
  assert.match(env.CLOUDFLARE_ACCOUNT_ID, /^[\da-f]{32}$/);
  if (admin) {
    assert.ok(!env.GITHUB_ACTIONS && !env.CLOUDFLARE_API_TOKEN && !env.CLOUDFLARE_API_BASE_URL);
  } else {
    assert.ok(env.CLOUDFLARE_API_TOKEN);
    assert.equal(env.GITHUB_EVENT_NAME, 'workflow_dispatch');
    assert.ok(JSON.parse(text.NIXCACHE_BACKUP_WORKFLOW_REFS).includes(env.GITHUB_WORKFLOW_REF));
  }
  const fresh = await inspect(text);
  if (operation === 'inspect' || operation === 'admin-inspect') {
    if (!admin) appendFileSync(env.GITHUB_OUTPUT, `fresh=${fresh}\n`);
    console.log(fresh ? '已确认独立新库，可以首次迁移' : '已核对现有服务，迁移前需要独立备份');
  } else {
    assert.equal(operation, admin ? 'admin-deploy' : 'deploy');
    await deploy(text, fresh);
  }
} catch {
  console.error(`::error::${step}失败，停止部署`);
  process.exitCode = 1;
}
