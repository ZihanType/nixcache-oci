// 备份经原生 CLI 及真实本地 Worker/D1，只有 GitHub 身份签发使用临时签名。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { glob, mkdtemp, readFile, rm } from 'node:fs/promises';
import { request } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import test from 'node:test';
import { promisify } from 'node:util';
import { endpoint, localMetadata } from './metadata-fixture.mjs';

const execute = promisify(execFile);
const binary = process.env.NIXCACHE_BIN;

test('只有授权的维护作业可独立取得认证加密的元数据备份', async t => {
  const root = await mkdtemp(join(tmpdir(), 'backup-'));
  t.after(() => rm(root, { recursive: true }));
  const pub = join(root, 'public');
  await execute('nix-store', ['--generate-binary-cache-key', 'backup-1', join(root, 'secret'), pub]);
  const trustedKey = (await readFile(pub, 'utf8')).trim();
  const { issuer, url, claims, requestToken } = await localMetadata(t, { trustedKey });
  const env = {
    ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
    ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, NIXCACHE_METADATA_URL: url,
    NIXCACHE_REPO: 'example/production', GITHUB_REPOSITORY: 'example/ci', GITHUB_RUN_ID: '321',
    GITHUB_RUN_ATTEMPT: '1', NIXCACHE_ARTIFACT_KEY: randomBytes(32).toString('base64'),
    NIXCACHE_PUBLIC_KEY: trustedKey,
  };
  const backup = (path, ...args) => execute(binary, ['backup', '--output', path, ...args], { env });
  await assert.rejects(backup(join(root, 'build')), { code: 1 });
  for (const [workflow, event] of [['gc', 'schedule'], ['backup', 'workflow_dispatch'], ['deploy', 'workflow_dispatch']]) {
    claims.workflow_ref = 'example/ci/.github/workflows/' + workflow + '.yml@refs/heads/main';
    claims.event_name = event;
    const sealed = join(root, workflow + '.enc');
    const plain = join(root, workflow + '.json');
    const { stdout, stderr } = await backup(sealed, ...(workflow === 'deploy' ? ['--expect-empty'] : []));
    for (const value of [env.NIXCACHE_ARTIFACT_KEY, trustedKey, env.NIXCACHE_REPO]) {
      assert.ok(!(stdout + stderr).includes(value));
      assert.ok(!(await readFile(sealed)).includes(value));
    }
    await execute(binary, ['artifact', 'open', 'backup', sealed, plain], { env });
    const result = JSON.parse(await readFile(plain, 'utf8'));
    assert.equal(result.repo, env.NIXCACHE_REPO);
    assert.deepEqual(result.paths, {});
    await assert.rejects(execute(binary, ['artifact', 'open', 'snapshot', sealed, plain + '.wrong'], { env }));
  }
});

// 时间点回退包含整个 D1（设备、待处理任务和迁移记录），独立的 Worker 配置不参与回退。
function rewind(db, file) {
  db.exec("ATTACH DATABASE '" + file + "' AS history");
  const all = type => db.prepare('SELECT name,sql FROM history.sqlite_schema WHERE type=?').all(type);
  const triggers = all('trigger');
  db.exec('PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE');
  for (const { name } of triggers) db.exec('DROP TRIGGER main.' + name);
  for (const { name } of all('table')) {
    if (name.startsWith('_cf_')) continue;
    const columns = db.prepare('PRAGMA main.table_info(' + name + ')').all().map(c => c.name).join(',');
    db.exec('DELETE FROM main.' + name + '; INSERT INTO main.' + name + ' SELECT ' + columns + ' FROM history.' + name);
  }
  for (const { sql } of triggers) db.exec(sql);
  db.exec('COMMIT; PRAGMA foreign_keys = ON; DETACH DATABASE history');
}

test('时间点恢复和导入备份都必须在维护中清除旧授权，重签并逐条核实后才能开放', async t => {
  const root = await mkdtemp(join(tmpdir(), 'recover-'));
  t.after(() => rm(root, { recursive: true }));
  const pub = join(root, 'public'), secret = join(root, 'secret');
  await execute('nix-store', ['--generate-binary-cache-key', 'restore-1', secret, pub]);
  const trustedKey = (await readFile(pub, 'utf8')).trim();
  const repo = 'fixture/local-cache';
  const { env, issuer, url, claims, requestToken, state, database, cf } = await localMetadata(t, { repo, trustedKey });
  const files = await Array.fromAsync(glob('**/*.sqlite', { cwd: state, withFileTypes: true }));
  const file = files.find(item => item.name !== 'metadata.sqlite' && item.parentPath.includes('/d1/'));
  const db = new DatabaseSync(join(file.parentPath, file.name));
  t.after(() => db.close());
  const history = join(root, 'history.sqlite');
  let marker, interrupt, at, gcTime;
  const replay = new Map();
  const gateway = await endpoint(t, (req, res) => {
    const headers = { ...req.headers };
    if (marker) headers['x-test-maintenance'] = marker;
    if (at && req.url === '/v1/recover') headers['x-test-time'] = at;
    if (gcTime && req.url === '/v1/gc') headers['x-test-time'] = gcTime;
    if (!marker && ['/v1/gc', '/v1/publish'].includes(req.url) && !replay.has(req.url)) {
      const chunks = [];
      req.on('data', chunk => chunks.push(chunk));
      req.on('end', () => {
        const body = Buffer.concat(chunks);
        if (req.url !== '/v1/gc' || JSON.parse(body).operation.confirm) replay.set(req.url, { headers, body });
      });
    }
    req.pipe(request(url + req.url, { method: req.method, headers }, response => {
      res.writeHead(response.statusCode);
      response.pipe(res);
    }));
  });
  const control = await endpoint(t, async (req, res) => {
    const [, action, id] = req.url.split('/');
    if (action === 'bookmark') db.exec("VACUUM INTO '" + history + "'");
    else if (action === 'interrupt') interrupt = true;
    else if (action === 'time') at = id;
    else if (action === 'gc-time') {
      gcTime = id;
      Object.assign(claims, { iat: +id, nbf: +id, exp: +id + 300 });
    }
    else if (action === 'replay') {
      const statuses = [];
      for (const [path, {headers, body}] of replay) {
        statuses.push(await new Promise(resolve => {
          request(url + path, { method: 'POST', headers }, response => {
            response.resume();
            resolve(response.statusCode);
          }).end(body);
        }));
      }
      return res.end(JSON.stringify(statuses));
    }
    else {
      const workflow = action === 'repair-recovered' ? 'repair' : action;
      claims.workflow_ref = 'example/ci/.github/workflows/' + workflow + '.yml@refs/heads/main';
      delete claims.iat;
      delete claims.nbf;
      delete claims.exp;
      claims.event_name = action === 'repair' ? 'workflow_run' : 'workflow_dispatch';
      claims.run_id = id;
    }
    res.end();
  });
  const account = '0'.repeat(32);
  const api = await endpoint(t, async (req, res) => {
    assert.equal(req.headers.authorization, 'Bearer local-api-test');
    const path = req.url.slice(('/accounts/' + account).length);
    let body = '';
    for await (const chunk of req) body += chunk;
    const input = body ? JSON.parse(body) : {};
    const ok = result => res.end(JSON.stringify({ success: true, errors: [], messages: [], result }));
    res.setHeader('Content-Type', 'application/json');
    try {
      const worker = '/workers/scripts/nixcache-metadata/secrets';
      if (path === worker && req.method === 'PUT') {
        assert.equal(input.name, 'NIXCACHE_MAINTENANCE');
        marker = input.text;
        return ok({ name: input.name, type: input.type });
      }
      if (path === worker + '/NIXCACHE_MAINTENANCE' && req.method === 'DELETE') {
        marker = undefined;
        return ok(null);
      }
      if (path.startsWith('/d1/database/' + database + '/time_travel/restore?bookmark=history')) {
        assert.ok(marker);
        rewind(db, history);
        if (interrupt) {
          interrupt = false;
          throw Error('模拟时间点恢复后连接中断');
        }
        return ok({ message: 'restored', bookmark: 'history', previous_bookmark: 'previous' });
      }
      assert.equal(path, '/d1/database/' + database + '/query');
      const results = db.prepare(input.sql).all(...(input.params ?? []));
      ok([{ success: true, results }]);
    } catch (error) {
      if (!error.message.includes('模拟')) console.error(error.message);
      res.writeHead(400).end(JSON.stringify({ success: false, errors: [{ code: 1, message: 'fixture' }] }));
    }
  });
  await execute('python3', ['test/cache-e2e.py', binary, '--recovery'], {
    env: { ...env, PATH: dirname(cf) + ':' + env.PATH, CLOUDFLARE_ACCOUNT_ID: account,
      CLOUDFLARE_API_BASE_URL: api, CLOUDFLARE_API_TOKEN: 'local-api-test', TEST_DATABASE: database,
      TEST_PUBLIC_KEY: trustedKey, TEST_SIGNING_KEY: secret, TEST_METADATA: gateway, TEST_CONTROL: control,
      ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2', ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken },
  });
});

test('无法重新登记的设备名必须在尝试暂停服务之前拒绝', async () => {
  await assert.rejects(execute(binary, [
    'recover', '--session', 'unused', 'begin', '--devices', 'name not supported', '--bookmark', 'history',
  ], { env: { PATH: '', NIXCACHE_D1_ID: 'aa', NIXCACHE_METADATA_URL: 'http://127.0.0.1:1' } }),
  { code: 1, stderr: /设备名/ });
});
