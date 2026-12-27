// cf d1 query 尚无 --local 实现。回环 API 使用真实 cf 和临时 D1，Worker 没有管理路由。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { glob } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { DatabaseSync } from 'node:sqlite';
import { test } from 'node:test';
import { promisify } from 'node:util';
import { endpoint, localMetadata } from './metadata-fixture.mjs';

export async function administrator(t, { state, database, cwd, cf, env }) {
  const files = await Array.fromAsync(glob('**/*.sqlite', { cwd: state, withFileTypes: true }));
  const storage = files.find(file => file.name !== 'metadata.sqlite' && file.parentPath.includes('/d1/'));
  assert.ok(storage);
  const db = new DatabaseSync(storage.parentPath + '/' + storage.name);
  t.after(() => db.close());
  const account = '0'.repeat(32);
  const requests = [];
  const api = await endpoint(t, async (req, res) => {
    assert.equal(req.url, '/accounts/' + account + '/d1/database/' + database + '/query');
    assert.equal(req.headers.authorization, 'Bearer local-api-test');
    let body = '';
    for await (const chunk of req) body += chunk;
    requests.push(body);
    const { sql, params = [] } = JSON.parse(body);
    res.setHeader('Content-Type', 'application/json');
    try {
      const results = db.prepare(sql).all(...params);
      res.end(JSON.stringify({ success: true, errors: [], messages: [], result: [{ success: true, results }] }));
    } catch {
      res.writeHead(400).end(JSON.stringify({ success: false, errors: [{ code: 1, message: 'query failed' }] }));
    }
  });
  const device = (...args) => promisify(execFile)(process.env.NIXCACHE_BIN, ['device', ...args], {
    cwd, env: { ...env, PATH: dirname(cf) + ':' + env.PATH, CLOUDFLARE_ACCOUNT_ID: account,
      CLOUDFLARE_API_BASE_URL: api, CLOUDFLARE_API_TOKEN: 'local-api-test' },
  });
  return { device, requests, db };
}

test('管理员可独立登记、列出和撤销设备，读取凭据不会交给 cf 或授予写权限', async t => {
  const fixture = await localMetadata(t);
  const { device, requests } = await administrator(t, fixture);
  const first = (await device('register', 'alpha')).stdout.trim();
  const second = (await device('register', 'beta')).stdout.trim();
  assert.ok(first.length > 32 && first !== second);
  await assert.rejects(device('register', 'alpha'), { code: 1, stdout: '' });
  assert.equal((await device('list')).stdout, 'alpha\nbeta\n');
  const read = async (value, route = '/v1/index', repo = 'example/production') => {
    const response = await fetch(fixture.url + route, {
      method: 'POST', headers: { authorization: 'Bearer ' + value, 'content-type': 'application/json' },
      body: JSON.stringify({ identity: { repo } }),
    });
    return response.status;
  };
  assert.equal(await read(first), 200);
  assert.equal(await read(first, '/v1/index', 'other/cache'), 401);
  assert.equal(await read(first, '/v1/publish'), 401);
  assert.equal(await read(first, '/v1/device'), 404);
  await device('revoke', 'alpha');
  assert.equal((await device('list')).stdout, 'beta\n');
  assert.equal(await read(first), 401);
  assert.equal(await read(second), 200);
  for (const token of [first, second]) assert.ok(!requests.join('').includes(token));
});

test('临时个人代理独立核对两项权限，验证索引后才允许本机读取', async t => {
  const repo = 'fixture/local-cache';
  const root = await mkdtemp(join(tmpdir(), 'device-test-'));
  t.after(() => rm(root, { recursive: true }));
  const secret = join(root, 'secret');
  const pub = join(root, 'public');
  await promisify(execFile)('nix-store', ['--generate-binary-cache-key', 'device-1', secret, pub]);
  const trustedKey = (await readFile(pub, 'utf8')).trim();
  const fixture = await localMetadata(t, { repo, trustedKey, deferMigration:'0013_reuse_batches.sql' });
  const { device, db } = await administrator(t, fixture);
  fixture.claims.run_id = '123';
  const calls = [];
  let failure = false;
  let misses = 0;
  let hold;
  const upstream = await endpoint(t, (req, res) => {
    misses++;
    res.writeHead(404).end();
  });
  const gateway = await endpoint(t, async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    assert.ok(!body.includes('fixture-pat') && !req.headers.authorization.includes('fixture-pat'));
    calls.push(req.url);
    if (hold) await hold.promise;
    if (failure) return res.writeHead(429).end('private-error');
    const response = await fetch(fixture.url + req.url, {
      method: 'POST', headers: { 'content-type': 'application/json', authorization: req.headers.authorization }, body,
    });
    res.writeHead(response.status).end(await response.text());
  });
  // 只写入测试样例。所有验收断言都从公开代理、命令和远端请求观察。
  const vault = new Map();
  const control = await endpoint(t, async (req, res) => {
    const [, action, hash] = req.url.split('/');
    if (action === 'vault') {
      let body = '';
      for await (const chunk of req) body += chunk;
      const { operation, service, secret } = JSON.parse(body);
      if (operation === 'store') vault.set(service, secret);
      if (operation === 'clear') vault.delete(service);
      if (operation === 'lookup') {
        if (!vault.has(service)) return res.writeHead(404).end();
        return res.end(vault.get(service));
      }
      return res.end();
    }
    if (action === 'upgrade') {
      const {stdout, stderr} = await fixture.migrate();
      assert.match(stdout + stderr, /0013_reuse_batches/);
      await fixture.migrate();
    }
    if (action === 'hold') {
      calls.length = 0;
      hold = Promise.withResolvers();
    }
    if (action === 'release') {
      hold.resolve();
      hold = null;
    }
    if (action === 'limit') failure = true;
    if (action === 'resume') failure = false;
    if (action === 'change') db.prepare(`UPDATE production_index SET entry =
      json_set(entry, '$.narinfo_meta.signatures[#]', 'other-1:fixture') WHERE store_hash = ?`).run(hash);
    if (action === 'delete') db.prepare('DELETE FROM production_index WHERE store_hash = ?').run(hash);
    if (action === 'corrupt') db.prepare(`UPDATE production_index SET entry =
      json_set(entry, '$.nar_size', 1) WHERE store_hash = ?`).run(hash);
    if (action === 'revoke') await device('revoke', 'laptop');
    res.end(JSON.stringify({ calls, misses, credentials: vault.size }));
  });
  const first = (await device('register', 'laptop')).stdout.trim();
  const second = (await device('register', 'desktop')).stdout.trim();
  await promisify(execFile)('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--personal'], {
    env: {
      ...process.env, TEST_PUBLIC_KEY: trustedKey, TEST_METADATA: gateway, TEST_FIRST: first, TEST_SECOND: second,
      TEST_SERVICE: fixture.url, TEST_SECRET: secret, TEST_CONTROL: control, TEST_UPSTREAM: upstream,
      ACTIONS_ID_TOKEN_REQUEST_URL: fixture.issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: fixture.requestToken,
    },
  });
});
