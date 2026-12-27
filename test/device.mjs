import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { join } from 'node:path';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { administrator } from './administrator.mjs';
import { test } from 'node:test';
import { promisify } from 'node:util';
import { endpoint, localMetadata } from './metadata-fixture.mjs';

test('管理员可独立登记、列出和撤销设备，读取凭据不会交给 cf 或授予写权限', async t => {
  const fixture = await localMetadata(t);
  const { device, mode, requests } = await administrator(t, fixture);
  const first = (await device('register', 'alpha')).stdout.trim();
  const second = (await device('register', 'beta')).stdout.trim();
  assert.ok(first.length > 32 && first !== second);
  await assert.rejects(device('register', 'alpha'), { code: 1, stdout: '' });
  assert.equal((await device('list')).stdout, 'alpha\nbeta\n');
  const read = async (value, route = '/v1/index', repo = 'example/production', query = {}) => {
    const response = await fetch(fixture.url + route, {
      method: 'POST', headers: { authorization: 'Bearer ' + value, 'content-type': 'application/json' },
      body: JSON.stringify({ identity: { repo }, ...query }),
    });
    return response.status;
  };
  assert.equal(await read(first), 200);
  assert.equal(await read(first, '/v1/index', 'other/cache'), 401);
  assert.equal(await read(first, '/v1/proofs', 'example/production', {hashes:['0'.repeat(32)]}), 401);
  assert.equal(await read(first, '/v1/publish'), 401);
  assert.equal(await read(first, '/v1/device'), 404);
  assert.equal(await read(first, '/v1/reuse-mode'), 404);
  assert.equal(await mode(), 'batch');
  for (const expected of ['single', 'batch']) {
    assert.equal(await mode(expected), expected);
    assert.equal(await mode(), expected);
    assert.equal(await read(first), 200);
    assert.equal(await read(second), 200);
  }
  await assert.rejects(mode('invalid'), {stdout:''});
  await assert.rejects(mode('--database', 'not-a-uuid', 'single'), {stdout:''});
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
