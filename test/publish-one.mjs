// 只在本地运行真实 Worker。测试密钥、D1、归档服务和读取方 Store 按次隔离。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash, createPrivateKey, sign } from 'node:crypto';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { request } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { endpoint, localMetadata } from './metadata-fixture.mjs';

const execute = promisify(execFile);

function post(url, headers, body) {
  return new Promise((resolve, reject) => {
    const data = Buffer.from(JSON.stringify(body));
    const req = request(url, {
      method: 'POST', headers: { ...headers, 'content-length': data.length },
    }, async response => {
      let text = '';
      for await (const chunk of response) text += chunk;
      resolve({ status: response.statusCode, text });
    });
    req.on('error', reject);
    req.end(data);
  });
}

// 以测试密钥重签每个冲突样例，使四种冲突都通过签名校验后才到达事务边界。
async function conflicts(url, headers, request, secret, trustedKey) {
  const [name, encoded] = (await readFile(secret, 'utf8')).trim().split(':');
  const key = Buffer.from(encoded, 'base64');
  const privateKey = createPrivateKey({ format: 'jwk', key: {
    kty: 'OKP', crv: 'Ed25519',
    d: key.subarray(0, 32).toString('base64url'), x: key.subarray(32).toString('base64url'),
  } });
  const corrupt = structuredClone(request);
  corrupt.entry.nar_size += 1;
  assert.equal((await post(url, headers, corrupt)).status, 401);
  const missing = entry => {
    const hash = '1'.repeat(32);
    entry.narinfo_meta.store_path = '/nix/store/' + hash + '-' + entry.name;
    entry.narinfo_meta.nar_basename = hash + '.nar.zst';
    entry.narinfo_meta.references = ['0'.repeat(32) + '-absent'];
  };
  for (const change of [
    missing,
    entry => { entry.name += '-other'; entry.narinfo_meta.store_path += '-other'; },
    entry => { entry.narinfo_meta.nar_hash = 'sha256:' + '0'.repeat(52); },
    entry => { entry.nar_size += 1; },
    entry => { entry.narinfo_meta.references = ['0'.repeat(32) + '-private-input']; },
  ]) {
    const body = structuredClone(request);
    const { entry } = body;
    change(entry);
    const { store_path: path, nar_hash: hash, references } = entry.narinfo_meta;
    const { stdout } = await execute('nix', [
      '--extra-experimental-features', 'nix-command', 'hash', 'convert', '--to', 'nix32', hash,
    ]);
    const refs = references.map(value => '/nix/store/' + value).join(',');
    const message = `1;${path};sha256:${stdout.trim()};${entry.nar_size};${refs}`;
    const signature = sign(null, Buffer.from(message), privateKey).toString('base64');
    entry.narinfo_meta.signatures = [name + ':' + signature];
    const result = await post(url, headers, body);
    if (change === missing) {
      assert.equal(result.status, 202);
      // 同轮预检必须继续报告待发布。缺失运行依赖不能登记为已生效的复用结果。
      const items = [{store_hash:'1'.repeat(32), fingerprint:message, public_key:trustedKey}];
      const batch_id = createHash('sha256').update(JSON.stringify(items)).digest('hex');
      const pending = await post(new URL('/v1/reuse',url), headers, {identity:body.identity,batch_id,items});
      assert.equal(pending.status,200);
      assert.deepEqual(JSON.parse(pending.text), [{Ok:{pending:true,published:null,official:null}}]);
      continue;
    }
    assert.equal(result.status, 409);
    assert.equal(result.text, 'Conflict');
  }
}

test('CI 并发发布、丢失响应后重试，独立空 Store 仍能通过只读代理复制并验签', async t => {
  const directory = await mkdtemp(join(tmpdir(), 'publish-'));
  t.after(() => rm(directory, { recursive: true }));
  const secret = join(directory, 'secret');
  const pub = join(directory, 'public');
  await execute('nix-store', ['--generate-binary-cache-key', 'publish-1', secret, pub]);
  const trustedKey = (await readFile(pub, 'utf8')).trim();
  const repo = 'fixture/local-cache';
  const { issuer, url, claims, requestToken } = await localMetadata(t, { repo, trustedKey });
  claims.run_id = '123';
  const ready = new Map();
  let beforePublish, afterPublish;
  let first;
  let retried = false;
  let malformedState = true;
  let readToken;
  let after;
  // 保留原 Host，OIDC 受众仍由真正的 Worker 校验。只在请求端模拟重复交付和丢失响应。
  const gateway = await endpoint(t, async (req, res) => {
    let text = '';
    for await (const chunk of req) text += chunk;
    const body = JSON.parse(text);
    if (req.url === '/v1/index') {
      readToken = req.headers.authorization;
      body.limit = 1;
      if (body.after) after = body.after;
    }
    const forward = () => post(url + req.url, req.headers, body);
    const original = req.url === '/v1/publish' && body.entry.name === 'private-input';
    if (original) {
      assert.deepEqual(Object.keys(body).sort(), ['entry', 'identity', 'manifest_digest']);
      if (!first) {
        const denied = await post(url + req.url, { ...req.headers, authorization: readToken }, body);
        assert.equal(denied.status, 401);
        assert.equal((await post(url + '/v1/unknown', req.headers, body)).status, 404);
        assert.equal((await post(url + req.url, req.headers, {...body, unexpected:true})).status, 401);
        const { identity, ...item } = body;
        const malformed = {identity, items:[{private:{...item, unexpected:true}}]};
        assert.equal((await post(url + '/v1/batch', req.headers, malformed)).status, 401);
        const results = await Promise.all([forward(), forward()]);
        assert.equal(results[0].status, 200);
        assert.deepEqual(results[0], results[1]);
        first = JSON.parse(results[0].text);
        assert.equal(first.published.retain_until - first.published.retained_at, 3 * 86400);
        // 跨过账本的整秒时间精度，重交后两个时间都必须不变。
        await delay(Math.max(0, (first.published.retained_at + 1) * 1000 - Date.now()));
        res.destroy();
        return;
      }
      retried = true;
    }
    if (req.url === '/v1/prepare') {
      const {identity, ...item} = body;
      ready.set(item.store_hash, item);
    }
    // 另一台机器生成了内容相同的批次，但首次未命中的第二项此时已经发布。
    let replay;
    if (req.url === '/v1/publish' && body.entry.name === 'second-input') {
      const items = [...ready.values()];
      const batch_id = createHash('sha256').update(JSON.stringify(items)).digest('hex');
      replay = () => post(url + '/v1/reuse', req.headers, {identity:body.identity, batch_id, items});
      beforePublish = await replay();
    }
    const result = await forward();
    if (replay) afterPublish = await replay();
    if (malformedState && retried && req.url === '/v1/prepare') {
      malformedState = false;
      const state = JSON.parse(result.text);
      assert.ok(state.published);
      return res.end(JSON.stringify({...state, pending:true}));
    }
    if (original) {
      assert.deepEqual(JSON.parse(result.text), first);
      await conflicts(url + req.url, req.headers, body, secret, trustedKey);
    }
    res.writeHead(result.status);
    res.end(result.text);
  });
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--publish-one'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: gateway,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
  assert.ok(retried);
  assert.ok(after);
  assert.equal(beforePublish.status, 200);
  assert.deepEqual(JSON.parse(beforePublish.text), [{Ok:first}, {Ok:{pending:false,published:null,official:null}}]);
  assert.equal(afterPublish.status, 200);
  assert.deepEqual(JSON.parse(afterPublish.text), [{Ok:first}, {Err:'recheck'}]);
});
