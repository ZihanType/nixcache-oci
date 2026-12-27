// 由回环签发服务分别模拟构建、修复和回收作业，允许独立控制 Worker 的回收时刻。
import { execFile } from 'node:child_process';
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { request } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { promisify } from 'node:util';
import { endpoint, localMetadata } from './metadata-fixture.mjs';
import { access, checkBlocked } from './reuse-checks.mjs';

const execute = promisify(execFile);

test('沿共享归档、官方依赖和环传播隔离，部分修复只恢复依赖完整的分支', async t => {
  const root = await mkdtemp(join(tmpdir(), 'isolation-'));
  t.after(() => rm(root, {recursive:true}));
  const secret = join(root, 'secret');
  const pub = join(root, 'public');
  await execute('nix-store', ['--generate-binary-cache-key', 'isolation-1', secret, pub]);
  const trustedKey = (await readFile(pub, 'utf8')).trim();
  const repo = 'fixture/local-cache';
  const {issuer, url, claims, requestToken} = await localMetadata(t, {repo, trustedKey});
  let time, identity, lost, replay;
  const items = new Map();
  const gateway = await endpoint(t, async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    if (['/v1/prepare', '/v1/reuse'].includes(req.url)) {
      const {identity:owner, ...payload} = JSON.parse(body);
      for (const item of payload.items ?? [payload]) {
        if (/-(bun-1\.4\.5|bridge)$/.test(item.fingerprint.split(';')[1])) {
          identity = owner;
          items.set(item.store_hash, item);
        }
      }
    }
    const headers = {...req.headers};
    if (time) headers['x-test-time'] = time;
    // 新压缩身份提交成功后丢弃响应。只比较真实提交和重放的结果、写行量。
    const replacement = req.url === '/v1/batch' && JSON.parse(body).items.some(({private:p}) =>
      p?.restore && p.restore.original !== p.entry.nar_digest);
    const upstream = request(url + req.url, {method:req.method, headers}, async response => {
      if (replacement && response.statusCode === 200) {
        let text = '';
        for await (const chunk of response) text += chunk;
        if (!lost) {
          lost = {body, text};
          return res.writeHead(503).end();
        }
        if (body === lost.body) replay = {text, cost:JSON.parse(response.headers['x-nixcache-d1'])};
        return res.end(text);
      }
      res.writeHead(response.statusCode);
      response.pipe(res);
    });
    upstream.end(body);
  });
  const control = await endpoint(t, async (req, res) => {
    if (req.url === '/renew') {
      const call = access({issuer, requestToken, url, claims}, identity);
      const result = await call('renew', 'renew', {identity, carried:{}});
      return res.writeHead(result.status).end(JSON.stringify(result.value));
    }
    if (req.url === '/preflight') {
      const checked = items.size === 2 && await checkBlocked({issuer, requestToken, url, claims}, identity, [...items.values()]);
      return res.end(JSON.stringify(checked));
    }
    const [, run, role, clock] = req.url.split('/');
    time = clock;
    for (const key of Object.keys(claims)) delete claims[key];
    claims.run_id = run;
    claims.workflow_ref = 'example/ci/.github/workflows/' + role + '.yml@refs/heads/main';
    claims.event_name = {build:'repository_dispatch', repair:'workflow_run', gc:'schedule'}[role] ?? 'workflow_dispatch';
    if (time) Object.assign(claims, {iat:+time, nbf:+time, exp:+time + 300});
    res.end();
  });
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--isolation'], {
    env: {
      ...process.env, TEST_PUBLIC_KEY:trustedKey, TEST_METADATA:gateway, TEST_SIGNING_KEY:secret,
      TEST_CONTROL:control, ACTIONS_ID_TOKEN_REQUEST_URL:issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN:requestToken,
    },
  });
  assert.ok(lost && replay, '新归档发布丢失响应后未重放原请求');
  assert.equal(replay.cost.written, 0);
  assert.deepEqual(JSON.parse(replay.text), JSON.parse(lost.text));
});
