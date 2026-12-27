// 仅供管理端在权限 0700 的独立目录执行。与生产部署、工作流身份完全分离。
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, existsSync, mkdirSync, readFileSync, statSync, symlinkSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { source } from '../actions/worker/config.mjs';
import { files, migrations } from '../actions/worker/package.mjs';
import { name, requireVacant } from './benchmark-cloud.mjs';
import { accountFor, cfEnvironment, readApi, versionFor } from './benchmark-control.mjs';

const [operation, folder, worker, branch] = process.argv.slice(2);
const root = resolve(folder);
const path = file => join(root, file);
const privateFile = file => JSON.parse(readFileSync(path(file)));
const save = (file, data) => writeFileSync(path(file), JSON.stringify(data), { flag: 'wx', mode: 0o600 });
const cli = join(source, 'node_modules/.bin/cf');
const env = cfEnvironment(root);
function cf(args) {
  return execFileSync(cli, args, { cwd:root, env, stdio:['ignore', 'pipe', 'pipe'], encoding:'utf8' });
}
const json = (...args) => JSON.parse(cf(args));
const scripts = () => json('workers', 'scripts', 'search', '--name', name);
const databases = () => json('d1', 'list', '--name', name);
const hash = content => createHash('sha256').update(content).digest('hex');
let stage = '核对管理身份';
let account;

async function get(route) {
  const body = await readApi('/accounts/' + account + route);
  assert.ok(body.success && (!body.result_info?.total_pages || body.result_info.total_pages === 1));
  return body.result;
}

function checkDatabase({ database }) {
  assert.match(database.uuid, /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/);
  const current = json('d1', 'get', database.uuid);
  assert.equal(current.name, name);
  assert.equal(current.uuid, database.uuid);
  assert.ok(current.created_at && current.created_at === database.created_at);
}

async function create(origin) {
  stage = '排除同名资源';
  requireVacant(databases(), scripts());
  assert.match(branch, /^bench\/metadata-18-[0-9]+$/);
  const key = readFileSync(join(root, '..', 'public'), 'utf8').trim();
  assert.match(key, /^benchmark-18-1:[A-Za-z0-9+/]{43}=$/);
  const ref = 'refs/heads/' + branch;
  const text = {
    NIXCACHE_PUBLIC_KEY:key, NIXCACHE_REPO:'fixture/local-cache',
    NIXCACHE_WORKFLOW_REF:'ZihanType/nixcache-oci/.github/workflows/metadata-benchmark.yml@' + ref,
    NIXCACHE_SOURCE_REFS:JSON.stringify([ref]),
    NIXCACHE_BACKUP_WORKFLOW_REFS:'[]', NIXCACHE_GC_WORKFLOW_REF:'disabled-gc',
    NIXCACHE_REPORT_WORKFLOW_REF:'disabled-report',
  };
  if (readFileSync(join(worker, 'cloudflare.config.ts'), 'utf8').includes('NIXCACHE_REPAIR_WORKFLOW_REF')) {
    text.NIXCACHE_REPAIR_WORKFLOW_REF = 'disabled-repair';
  }
  const sql = migrations(worker);
  const build = {};
  for (const file of files) {
    const input = join(worker, 'build', file);
    const bytes = readFileSync(input);
    if (file.endsWith('.wasm')) assert.ok(WebAssembly.validate(bytes));
    build[file] = hash(bytes);
    cpSync(input, path('build/' + file));
  }
  cpSync(join(worker, 'migrations'), path('migrations'), { recursive:true });
  cpSync(join(worker, 'package.json'), path('package.json'));
  symlinkSync(join(source, 'node_modules'), path('node_modules'));
  const start = { account, origin, text, build, migrations:Object.fromEntries(
    Object.entries(sql).map(([file, content]) => [file, hash(content)])), createdAt:Date.now() };
  save('preflight.json', start);
  stage = '创建独立 D1';
  // 两版都优先放在北美东部，记录实际落点。避免管理机和 Linux 测试机跨洲影响结果。
  const database = json('d1', 'create', '--name', name, '--primary-location-hint', 'enam');
  save('created.json', { ...start, database });
  assert.equal(database.name, name);
}

async function deploy(record) {
  const { database:{ uuid:id }, text } = record;
  assert.ok(!existsSync(path('deployment.json')) && !existsSync(path('versions.json')));
  assert.deepEqual(scripts(), []);
  stage = '生成独立配置并核对预构建绑定';
  for (const file of ['vite.config.ts', 'package-lock.json']) cpSync(join(source, file), path(file));
  const config = `import { bindings, defineConfig } from 'cf/config';
export default defineConfig({ worker: {
  name: '${name}', workersDev:true, previewUrls:false, compatibilityDate:'2026-12-01',
  entrypoint:'./build/worker/shim.mjs',
  observability:{ enabled:true, redactQueryString:true,
    logs:{enabled:true, headSamplingRate:1, invocationLogs:true, persist:true},
    traces:{enabled:true, headSamplingRate:0.1, persist:true} },
  env:{ DB:bindings.d1({ id:'${id}', name:'${name}' }),
    ...Object.fromEntries(Object.entries(${JSON.stringify(text)}).map(([k,v]) => [k,bindings.text(v)])) },
} });`;
  writeFileSync(path('cloudflare.config.ts'), config, {mode:0o600});
  for (const [file, digest] of Object.entries(record.build)) assert.equal(hash(readFileSync(path('build/' + file))), digest);
  for (const [file, digest] of Object.entries(record.migrations)) assert.equal(hash(readFileSync(path('migrations/' + file))), digest);
  cf(['build']);
  const out = '.cloudflare/output/v1/workers/default/';
  const actual = privateFile(out + 'worker.config.json');
  assert.equal(actual.name, name);
  assert.equal(actual.workersDev, true);
  assert.equal(actual.previewUrls, false);
  const expected = Object.fromEntries(Object.entries(text).map(([k, value]) => [k, {type:'text', value}]));
  assert.deepEqual(actual.env, { ...expected, DB:{type:'d1', name, id} });
  const [wasm] = Object.keys(actual.manifest.modules);
  assert.equal(actual.manifest.modules[wasm].type, 'wasm');
  assert.equal(hash(readFileSync(path(out + 'bundle/' + wasm))), record.build['index_bg.wasm']);
  cf(['deploy', '--prebuilt', '--no-provision', '--dry-run']);
  stage = '迁移独立新库';
  const migrate = cmd => cf(['d1','migrations',cmd,id,'--dir','migrations']);
  if (operation === 'deploy') {
    assert.deepEqual(JSON.parse(migrate('list')).map(row => row.Name), Object.keys(record.migrations));
    migrate('apply');
  }
  // 创建记录与绑定仍匹配，迁移成功但脚本尚不存在时才可再次预检部署。
  assert.deepEqual(JSON.parse(migrate('list')), []);
  stage = '部署正式入口';
  checkDatabase(record);
  assert.deepEqual(scripts(), []);
  const started = Date.now();
  cf(['deploy','--prebuilt','--no-provision']);
  save('deployment.json', { started, completed:Date.now(), worker:json('workers','get',name), scripts:scripts() });
  save('versions.json', json('workers','versions','list','--worker',name));
}

async function verify(record) {
  stage = '回读部署归属、域名和版本';
  const deployed = privateFile('deployment.json');
  const info = json('workers','get',name);
  assert.equal(info.name, name);
  assert.ok(info.id && info.id === deployed.worker.id);
  const versions = privateFile('versions.json');
  const current = json('workers','versions','list','--worker',name);
  versionFor(current,versions);
  assert.deepEqual(scripts(), deployed.scripts);
  const script = '/workers/scripts/' + name;
  const domain = await get(script + '/subdomain');
  assert.equal(domain.enabled, true);
  assert.equal(domain.previews_enabled, false);
  stage = '回读绑定和观测';
  const bindings = await get(script + '/bindings');
  assert.equal(bindings.length, 1 + Object.keys(record.text).length);
  assert.ok(bindings.some(b => b.type === 'd1' && b.name === 'DB' && b.id === record.database.uuid));
  for (const [key, value] of Object.entries(record.text)) {
    assert.ok(bindings.some(b => b.type === 'plain_text' && b.name === key && b.text === value));
  }
  assert.equal(info.logpush,false);
  assert.deepEqual(info.tail_consumers ?? [], []);
  const { enabled, redact_query_string, logs, traces } = info.observability;
  assert.ok(enabled && redact_query_string && logs.invocation_logs);
  for (const [stream, rate] of [[logs, 1], [traces, 0.1]]) {
    assert.ok(stream.enabled && stream.persist);
    assert.equal(stream.head_sampling_rate, rate);
    assert.deepEqual(stream.destinations ?? [], []);
  }
  return { info, bindings, domain, at:Date.now() };
}

try {
  process.umask(0o077);
  assert.ok(!process.env.GITHUB_ACTIONS && !process.env.CLOUDFLARE_API_TOKEN && !process.env.CLOUDFLARE_API_BASE_URL);
  if (operation === 'create') mkdirSync(root);
  assert.equal(statSync(root).mode & 0o077, 0);
  assert.equal(cf(['--version']).trim(), '1.2.0');
  const auth = json('auth','whoami','--json');
  assert.ok(auth.authSource.startsWith('OAuth'));
  for (const scope of ['workers_scripts:write','d1:write','workers_observability:read']) assert.ok(auth.scopes.includes(scope));
  account = env.CLOUDFLARE_ACCOUNT_ID = accountFor(auth);
  const { subdomain } = await get('/workers/subdomain');
  assert.match(subdomain, /^[a-z0-9-]+$/);
  const origin = 'https://' + name + '.' + subdomain + '.workers.dev';
  if (operation === 'create') await create(origin);
  const record = privateFile('created.json');
  assert.equal(record.account, account);
  assert.equal(record.origin, origin);
  stage = '核对新建 D1 身份';
  checkDatabase(record);
  if (operation === 'deploy' || operation === 'resume') await deploy(record);
  if (['verify','deploy','resume','cleanup'].includes(operation)) {
    const checked = await verify(record);
    if (operation === 'cleanup') {
      stage = '只清理匹配本次创建记录的服务及数据库';
      assert.match(checked.info.id, /^[0-9a-f]{32}$/);
      cf(['workers','delete',checked.info.id,'--force']);
      assert.deepEqual(scripts(), []);
      checkDatabase(record);
      cf(['d1','delete',record.database.uuid,'--force']);
      requireVacant(databases(), scripts());
      save('cleanup.json', { checked, at:Date.now() });
    } else save('verified-' + checked.at + '.json', checked);
  } else assert.equal(operation, 'create');
  console.log('基准管理步骤通过', operation);
} catch (error) {
  if (error.stderr) {
    const output = error.stderr.toString();
    console.error('控制面状态', output.match(/Status code: (\d+)/)?.[1] ?? 'unknown',
      output.match(/\b(?:ENOTFOUND|ETIMEDOUT|ECONNRESET|EACCES|EPERM|EAI_AGAIN)\b/)?.[0] ?? '');
  }
  console.error(stage, '失败', error.name, error.statusCode ?? error.status ?? '', error.stack?.split('\n').filter(s => s.includes('benchmark-deploy.mjs:')).join(' ') ?? '');
  process.exitCode = 1;
}
