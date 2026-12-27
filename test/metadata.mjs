// 从原生命令观察身份与故障。模拟边界只有 Actions 的签发接口和外部服务故障。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { endpoint, localMetadata } from './metadata-fixture.mjs';
import { access } from './reuse-checks.mjs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { promisify } from 'node:util';

const execute = promisify(execFile);
const privateInput = 'a'.repeat(40) + '-' + 'b'.repeat(64);
const secret = 'private-job-request-token';
const token = 'private-jwt';
const repo = 'example/production';

async function client(t, issuer, metadata, input = privateInput) {
  const directory = await mkdtemp(join(tmpdir(), 'metadata-'));
  t.after(() => rm(directory, { recursive: true }));
  const path = join(directory, 'input-id');
  await writeFile(path, input);
  const env = {
    ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
    ACTIONS_ID_TOKEN_REQUEST_TOKEN: secret, GITHUB_RUN_ID: '321', GITHUB_RUN_ATTEMPT: '1',
    NIXCACHE_METADATA_URL: metadata, NIXCACHE_REPO: repo, NIXCACHE_SOURCE_REF: 'refs/heads/feature',
  };
  return (overrides = {}, operation = 'metadata') => execute(process.env.NIXCACHE_BIN, [operation, '--input-id-file', path],
    { env: { ...env, ...overrides } });
}

test('受信作业取得短期身份并读取空索引，只输出条目数', async t => {
  const issuer = await endpoint(t, (req, res) => {
    const query = new URL(req.url, 'http://localhost').searchParams;
    assert.equal(query.get('api-version'), '2');
    assert.match(query.get('audience'), /^nixcache:read:[a-f0-9]{64}$/);
    assert.equal(req.headers.authorization, 'Bearer ' + secret);
    res.end(JSON.stringify({ value: token }));
  });
  const metadata = await endpoint(t, (req, res) => {
    assert.equal(req.url, '/v1/index');
    assert.equal(req.headers.authorization, 'Bearer ' + token);
    res.end(JSON.stringify({ entries: [], cursor: 0 }));
  });
  const run = await client(t, issuer, metadata);
  assert.deepEqual(await run(), { stdout: '{"entries":0}\n', stderr: '' });
});

test('身份和服务故障不能伪装为空索引或泄露错误正文', async t => {
  let status, issuerStatus, data;
  const issuer = await endpoint(t, (req, res) => {
    res.writeHead(issuerStatus);
    res.end(JSON.stringify({ value: token }));
  });
  const metadata = await endpoint(t, (req, res) => {
    res.writeHead(status);
    res.end(data);
  });
  const run = await client(t, issuer, metadata);
  for (const failure of [401, 403, 429, 503, 404, 302, 200]) {
    for (const fromIssuer of [false, true]) {
      if (failure === 200 && fromIssuer) continue;
      issuerStatus = fromIssuer ? failure : 200;
      status = fromIssuer ? 200 : failure;
      data = failure === 200 ? 'invalid ' + privateInput + secret : '{"entries":[]}';
      const message = [401, 403].includes(failure) ? '元数据身份被拒绝' : '元数据服务不可用';
      await assert.rejects(run(), { code: 1, stdout: '', stderr: message + '\n' });
    }
  }
});

test('在本地 D1 应用迁移，受信工作流经实际 Worker 读到空索引', async t => {
  const { issuer, url } = await localMetadata(t);
  const run = await client(t, issuer, url);
  assert.deepEqual(await run(), { stdout: '{"entries":0}\n', stderr: '' });
});

const rejected = { code: 1, stdout: '', stderr: '元数据身份被拒绝\n' };

test('并发首次读取只接受一份输入，同轮再读减少 D1 查询且仍核对身份', async t => {
  const service = await localMetadata(t);
  const first = {repo, run_id:'321', run_attempt:'1', input_hash:'a'.repeat(64), source_ref:'refs/heads/feature'};
  const other = {...first, input_hash:'b'.repeat(64)};
  const lookup = identity => access(service, identity)('lookup', 'read', {identity, store_hash:'0'.repeat(32)});
  const results = await Promise.all([lookup(first), lookup(other)]);
  assert.deepEqual(results.map(r => r.status).sort(), [200, 401]);
  const winner = results.findIndex(r => r.status === 200);
  const accepted = [first, other][winner];
  const repeated = await lookup(accepted);
  assert.equal(repeated.status, 200);
  assert.deepEqual(repeated.value, results[winner].value);
  assert.equal(repeated.cost.written, 0);
  t.diagnostic(`首次查询 ${results[winner].cost.queries} 条，同轮再读 ${repeated.cost.queries} 条`);
  assert.ok(repeated.cost.queries < results[winner].cost.queries);
  assert.equal((await lookup({...accepted, source_ref:'refs/heads/other'})).status, 401);
  service.claims.tamper = true;
  assert.equal((await lookup(accepted)).status, 401);
});

test('校验签名、工作流、用途、缓存目标、轮次与输入，不信任调用方自报的权限', async t => {
  const { claims, issuer, url } = await localMetadata(t);
  const run = await client(t, issuer, url);
  for (const change of [
    { iss: 'https://example.invalid' }, { exp: Math.floor(Date.now() / 1000) - 1 },
    { nbf: Math.floor(Date.now() / 1000) + 600 }, { repository: 'another/ci' },
    { workflow_ref: 'example/ci/.github/workflows/other.yml@refs/heads/main' },
    { workflow_ref: 'example/ci/.github/workflows/build.yml@refs/heads/untrusted' },
    { event_name: 'pull_request_target' }, { run_id: '123' }, { run_attempt: '2' },
    { aud: 'nixcache:publish:wrong' }, { tamper: true },
  ]) {
    Object.assign(claims, change);
    await assert.rejects(run(), rejected);
    for (const key of Object.keys(change)) delete claims[key];
  }
  await assert.rejects(run({ NIXCACHE_REPO: 'other/cache' }), rejected);
  const response = await fetch(url + '/v1/index', { method: 'POST', body: '{}' });
  assert.equal(response.status, 401);
});

test('同一轮认定首份受信输入，更换输入后即便重新取得有效令牌也失败', async t => {
  const { issuer, url } = await localMetadata(t);
  const initial = await client(t, issuer, url);
  const changed = await client(t, issuer, url, 'c'.repeat(40) + '-' + 'd'.repeat(64));
  await initial();
  await assert.rejects(changed(), rejected);
  await initial();
});

test('public-nix-ci 默认不限制私有来源分支，公共工作流身份保持不变', async t => {
  const { claims, issuer, url } = await localMetadata(t);
  const run = await client(t, issuer, url);
  await run({ NIXCACHE_SOURCE_REF: 'refs/heads/main' });
  claims.run_id = '322';
  await run({ NIXCACHE_SOURCE_REF: 'refs/heads/topic', GITHUB_RUN_ID: claims.run_id });
});

test('来源限制仅约束上传，在绑定同一轮输入后仍允许读取', async t => {
  const { claims, issuer, url } = await localMetadata(t, { sources: ['refs/heads/main'] });
  const run = await client(t, issuer, url);
  for (const source of ['', 'main', 'refs/heads/feature', 'refs/heads/main-extra','refs/heads/main']) {
    claims.run_id = String(Number(claims.run_id ?? 321) + 1);
    const env = { NIXCACHE_SOURCE_REF: source, GITHUB_RUN_ID: claims.run_id };
    await run(env);
    if (source === 'refs/heads/main') await run(env, 'publish-status');
    else await assert.rejects(run(env, 'publish-status'), rejected);
    await assert.rejects(run({ ...env, NIXCACHE_SOURCE_REF: 'refs/heads/other' }), rejected);
  }
});

test('受信构建只读查询官方证明，只返回请求中的有效命中', async t => {
  const service = await localMetadata(t);
  const identity = {repo, run_id:'321', run_attempt:'1', input_hash:'a'.repeat(64)};
  const call = access(service, identity);
  const hashes = ['0'.repeat(32), '1'.repeat(32)];
  // 与构建前读取索引一样，先绑定本轮输入，单独计量证明读取。
  assert.equal((await call('index', 'read', {identity})).status, 200);
  const result = await call('proofs', 'read', {identity, hashes});
  assert.equal(result.status, 200);
  assert.deepEqual(result.value, []);
  assert.equal(result.cost.written, 0);

  // 与 finish_round.py 的离线官方样例相同，使用其 path-info 签名在另一构建中登记。
  const producer = {...identity, run_id:'320'};
  const hash = '5sc7wjjhx2y9gmmcagai9nkvardf0gg6';
  const evidence = {
    store_path:'/nix/store/' + hash + '-libSystem-B', nar_size:432, references:[],
    nar_hash:'sha256-ReMsYzigTkqkmwASOY/BUutxCKUHdjL5xe2LJqNJvOw=',
    signature:'cache.nixos.org-1:fFGfj6eZeickwU5RdMOxeb3hdsb3LDmnVMIovajb5jsJZwZmoDX+8mOE4yLOa83XswxjFtIMoExI7xOo5NAVAg==',
  };
  const fingerprint = '1;' + evidence.store_path + ';sha256:1v5w96ijd2zdqpwk4xh7ll473ssjq67kj4h0kfj4lkm071ijrqs5;432;';
  const saved = await access(service, producer)('official', 'publish', {identity:producer, fingerprint, evidence});
  assert.equal(saved.status, 200);
  const mixed = await call('proofs', 'read', {identity, hashes:[...hashes, hash]});
  assert.deepEqual(mixed.value, [evidence]);
  assert.equal(mixed.cost.written, 0);
  assert.deepEqual((await call('proofs', 'read', {identity, hashes})).value, []);
});

test('官方证明每批接受 1 至 64 个不同的 Store 哈希，拒绝错误用途和轮次输入', async t => {
  const service = await localMetadata(t);
  const identity = {repo, run_id:'321', run_attempt:'1', input_hash:'a'.repeat(64)};
  const call = access(service, identity);
  const hashes = Array.from({length:64}, (_,i) => String(i).padStart(32,'0'));
  const query = batch => call('proofs', 'read', {identity, hashes:batch});
  assert.equal((await query(hashes)).status, 200);
  assert.equal((await query([hashes[0]])).status, 200);
  assert.equal((await call('proofs', 'publish', {identity, hashes})).status, 401);
  const changed = {...identity, input_hash:'b'.repeat(64)};
  assert.equal((await access(service,changed)('proofs', 'read', {identity:changed, hashes})).status, 401);
  for (const invalid of [[], [hashes[0], hashes[0]], [...hashes, '1'.repeat(32)], ['invalid']]) {
    assert.equal((await query(invalid)).status, 401);
  }
});
