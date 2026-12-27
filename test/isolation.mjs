// 由回环签发服务分别模拟构建、修复和回收作业，允许独立控制 Worker 的回收时刻。
import { execFile } from 'node:child_process';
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
  let time, identity;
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
    const upstream = request(url + req.url, {method:req.method, headers}, response => {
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
    claims.event_name = {build:'repository_dispatch', repair:'workflow_run', gc:'schedule'}[role];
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
});
