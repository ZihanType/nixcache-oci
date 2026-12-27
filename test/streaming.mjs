// 真实双环境，所有控制点和模拟身份都留在回环地址。
import assert from 'node:assert/strict';
import { request } from 'node:http';
import { execFile } from 'node:child_process';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { promisify } from 'node:util';
import { endpoint, localMetadata } from './metadata-fixture.mjs';

const execute = promisify(execFile);

async function fixture(t) {
  const directory = await mkdtemp(join(tmpdir(), 'stream-'));
  t.after(() => rm(directory, { recursive: true }));
  const secret = join(directory, 'secret');
  const pub = join(directory, 'public');
  await execute('nix-store', ['--generate-binary-cache-key', 'stream-1', secret, pub]);
  const trustedKey = (await readFile(pub, 'utf8')).trim();
  const repo = 'fixture/nixcache-oci-retention-test-123-1';
  const { issuer, url, claims, requestToken } = await localMetadata(t, { repo, trustedKey });
  claims.run_id = '123';
  return { secret, trustedKey, issuer, url, requestToken, claims };
}

test('甲在 B 构建期间发布 A，乙先未命中再实际复制并验签，B 失败后仍可复用', async t => {
  const { secret, trustedKey, issuer, url, requestToken } = await fixture(t);
  // 两台机器各有读身份，只有甲申请发布身份。短时突发超过签发预算由回环签发服务拒绝。
  let issued = 0;
  const oidc = await endpoint(t, async (req, res) => {
    if (++issued > 4) return res.writeHead(429).end();
    const upstream = await fetch(issuer + req.url, { headers: { authorization: req.headers.authorization } });
    res.writeHead(upstream.status).end(await upstream.text());
  });
  // 透明转发保留 Host，确保 Worker 自行核对受众。第一次成功提交后中断返回通道。
  let lost, replayed = false, requests = 0;
  const latency = [];
  const gateway = await endpoint(t, async (req, res) => {
    let text = '';
    for await (const chunk of req) text += chunk;
    const payload = JSON.parse(text);
    if (['/v1/batch', '/v1/publish', '/v1/prepare'].includes(req.url)) requests++;
    const start = performance.now();
    const result = await new Promise((resolve, reject) => {
      const send = request(url + req.url, { method: 'POST', headers: req.headers }, async response => {
        let body = '';
        for await (const chunk of response) body += chunk;
        resolve({status:response.statusCode, body});
      });
      send.on('error', reject);
      send.end(text);
    });
    if (req.url === '/v1/batch') {
      latency.push(performance.now() - start);
      assert.ok(payload.items.every(item => item.prepare || item.private || item.official));
      if (!lost && result.status === 200 && payload.items.some(item => item.private)) {
        lost = text;
        return res.destroy();
      }
      if (text === lost) replayed = true;
    }
    res.writeHead(result.status).end(result.body);
  });
  const { stdout } = await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--streaming'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: oidc + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: gateway,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
  latency.sort((a,b) => a - b);
  t.diagnostic(`OIDC 签发 ${issued} 次，发布请求 ${requests} 次，批次往返中位数 ${latency[latency.length >> 1]?.toFixed(1)} ms。${stdout.trim()}`);
  assert.ok(replayed, '提交响应丢失后应重交同一批元数据');
  assert.ok(requests < 38, '19 个产物的预检与提交应能合并');
});

test('传输繁忙时钩子立即返回，短暂故障可重试，持续中断留待补漏，校验错误必须失败', async t => {
  const { secret, trustedKey, issuer, url, requestToken } = await fixture(t);
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--stream-faults'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: url,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
});

test('构建会话只签名已核准的选定输出，Action 交付钩子并在命令退出前排空', async t => {
  const { secret, trustedKey, issuer, url, requestToken } = await fixture(t);
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--build-notifications'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: url,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
});

test('平台收尾签发加密回执，整轮统一续期，失败重跑只沿用原输入及来源尝试的有效回执', async t => {
  const { secret, trustedKey, issuer, url, requestToken, claims } = await fixture(t);
  const reads = [];
  let time, lost = false;
  const gateway = await endpoint(t, async (req,res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    if (claims.run_attempt === '10') reads.push(req.url);
    if (['/v1/freeze','/v1/verify'].includes(req.url)) {
      assert.deepEqual(Object.keys(JSON.parse(body)).sort(), ['digest','identity','renewed_at','round']);
      assert.doesNotMatch(body, /private-input|nix\/store|fixture-secret/);
    }
    const headers = {...req.headers};
    if (time) headers['x-test-time'] = time;
    const forward = request(url + req.url, {method:req.method,headers}, response => {
      if (!lost && req.url === '/v1/freeze' && response.statusCode === 200) {
        lost = true;
        response.resume();
        return res.destroy();
      }
      res.writeHead(response.statusCode);
      response.pipe(res);
    });
    forward.end(body);
  });
  const rounds = await endpoint(t, (req,res) => {
    [, claims.run_attempt, time] = req.url.split('/');
    delete claims.iat;
    delete claims.nbf;
    delete claims.exp;
    if (time) Object.assign(claims, {iat:+time,nbf:+time,exp:+time + 300});
    res.end();
  });
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--finish-round'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: gateway, TEST_ROUNDS: rounds,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
  assert.ok(lost, '回环网关应丢弃首次冻结的成功响应');
  assert.deepEqual([...new Set(reads)], ['/v1/verify'], '验收重试只能查询首次冻结记录');
});

test('从独立 Store 核对构建前未命中、只查询、同轮跨机复制与下一轮复用',async t=>{
  const { secret, trustedKey, issuer, url, requestToken, claims } = await fixture(t);
  // 每次换一轮，让隔离 Store 的探针在宿主机上确实不存在。
  claims.run_id = String(Date.now());
  const rounds = await endpoint(t, (req,res) => {
    claims.run_attempt = req.url.slice(1);
    res.end();
  });
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--measure'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: url, TEST_ROUNDS: rounds, TEST_OBSERVATION_RUN: claims.run_id,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
});
