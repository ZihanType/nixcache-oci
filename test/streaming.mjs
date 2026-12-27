// 真实双环境，所有控制点和模拟身份都留在回环地址。
import assert from 'node:assert/strict';
import { request } from 'node:http';
import { execFile } from 'node:child_process';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { promisify } from 'node:util';
import { administrator } from './administrator.mjs';
import { endpoint, localMetadata } from './metadata-fixture.mjs';
import { access, checkIsolated, checkRegistration, emptyCost, measure } from './reuse-checks.mjs';

const execute = promisify(execFile);

async function fixture(t) {
  const directory = await mkdtemp(join(tmpdir(), 'stream-'));
  t.after(() => rm(directory, { recursive: true }));
  const secret = join(directory, 'secret');
  const pub = join(directory, 'public');
  await execute('nix-store', ['--generate-binary-cache-key', 'stream-1', secret, pub]);
  const trustedKey = (await readFile(pub, 'utf8')).trim();
  const repo = 'fixture/local-cache';
  const service = await localMetadata(t, { repo, trustedKey });
  service.claims.run_id = '123';
  return { secret, trustedKey, ...service };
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
  let lost, replayed = false, requests = 0, unselected = false;
  const latency = [];
  // 同一逻辑预检或发布重复执行只计一份逐项成本。响应丢失、重查与重试均计入实际请求。
  const checks = new Set(), submissions = new Set();
  let singles = 0, reads = 0;
  const gateway = await endpoint(t, async (req, res) => {
    let text = '';
    for await (const chunk of req) text += chunk;
    const payload = JSON.parse(text);
    if (['/v1/batch', '/v1/reuse', '/v1/publish', '/v1/prepare', '/v1/official'].includes(req.url)) {
      requests++;
      const group = ['/v1/reuse', '/v1/prepare'].includes(req.url) ? checks : submissions;
      if (!payload.items) singles++;
      for (const item of payload.items ?? [payload.item]) group.add(JSON.stringify(item));
    }
    if (req.url === '/v1/proofs') reads++;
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
    if (['/v1/reuse', '/v1/batch'].includes(req.url)) {
      latency.push(performance.now() - start);
      assert.ok(payload.items.every(item => item.fingerprint || item.private || item.official));
      unselected ||= payload.items.some(item => item.fingerprint?.split(';')[1].endsWith('-unselected'));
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
  assert.ok(!unselected, '图外未签名依赖不能触发预检');
  t.diagnostic(`独立预检 ${checks.size} 项，发布 ${submissions.size} 项，未合批请求 ${singles} 次，只读补证 ${reads} 次。`);
  assert.equal(singles, 0);
  assert.equal(checks.size, 24, '预检须覆盖实际观察到的 23 个后台产物及独立探针');
  assert.equal(submissions.size, checks.size, '本轮均为首次发布，每项按独立提交计一次');
  assert.ok(requests < checks.size + submissions.size, '计入所有重放后仍需比同一批操作逐项执行更省请求');
});

test('收尾只从本机 Store 核实已登记路径，证据丢失时拒发回执', async t => {
  const { secret, trustedKey, issuer, url, requestToken } = await fixture(t);
  const lookups = [];
  const upstream = await endpoint(t, (req, res) => {
    if (req.url === '/nix-cache-info') return res.end('StoreDir: /nix/store\n');
    lookups.push(req.url);
    res.writeHead(404).end();
  });
  const { stdout } = await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--capture-query'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: url, TEST_UPSTREAM: upstream,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
  t.diagnostic(stdout.trim());
  assert.equal(lookups.length, 0, '收尾不得向替代源查询本机缺失的路径');
});

test('收尾补齐已知共享依赖，非环产物首次提交即可读，暖轮沿用原归档', async t => {
  const service = await fixture(t);
  const { secret, trustedKey, issuer, url, requestToken, claims } = service;
  const { mode } = await administrator(t, service);
  const rounds = await endpoint(t, async (req, res) => {
    claims.run_attempt = req.url.slice(1);
    if (claims.run_attempt === '3') await mode('single');
    if (claims.run_attempt === '4') await mode('batch');
    res.end();
  });
  let batches = 0, pending = 0, held, advanced = false;
  const usage = Object.fromEntries([1,2,3,4,5].map(n=>[n,emptyCost()]));
  const singles = new Set(), redirects = emptyCost();
  const costs = {2:emptyCost(),3:emptyCost(),4:emptyCost()};
  const warm = [], registration = emptyCost();
  let warmIdentity;
  const gateway = await endpoint(t, async (req, res) => {
    let text = '';
    for await (const chunk of req) text += chunk;
    const headers = {...req.headers};
    headers['x-test-usage'] = '1';
    const upstream = request(url + req.url, { method: req.method, headers }, async response => {
      let body = '';
      for await (const chunk of response) body += chunk;
      const total = usage[claims.run_attempt];
      const cost = JSON.parse(response.headers['x-test-usage']);
      measure(total, cost);
      if (costs[claims.run_attempt] && ['/v1/reuse','/v1/prepare'].includes(req.url)) {
        measure(costs[claims.run_attempt], cost);
        if (claims.run_attempt === '3') {
          if (req.url === '/v1/reuse') measure(redirects, cost);
          else if (JSON.parse(body).published) singles.add(JSON.parse(text).store_hash);
        }
      }
      res.setHeader('x-nixcache-d1',response.headers['x-nixcache-d1']);
      if (['/v1/batch', '/v1/reuse'].includes(req.url) && response.statusCode === 200) {
        batches++;
        const results = JSON.parse(body);
        pending += results.filter(result => result.Ok?.pending).length;
        const {items} = JSON.parse(text);
        if (claims.run_attempt === '2' && results.some((r,i) => items[i].fingerprint && r.Ok?.published)) {
          warmIdentity = JSON.parse(text).identity;
          measure(registration, cost);
          warm.push(...items.flatMap((item,i) => item.fingerprint && results[i].Ok?.published ? [item] : []));
        }
        // 暂扣第一组基础依赖的预检响应，只有独立分支收到回复才能放行。
        if (claims.run_attempt === '1' && JSON.parse(text).items.some(i => i.fingerprint?.includes('-base'))) {
          if (!held) {
            held = Promise.withResolvers();
            const deadline = setTimeout(() => held.resolve(), 5000);
            await held.promise;
            clearTimeout(deadline);
            held.closed = true;
          } else if (!held.closed) {
            advanced = true;
            held.resolve();
          }
        }
      }
      res.writeHead(response.statusCode).end(body);
    });
    upstream.end(text);
  });
  const { stdout } = await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--capture-order'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: gateway, TEST_ROUNDS: rounds,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
  t.diagnostic(`五次收尾共 ${batches} 批，待发布 ${pending} 项。${stdout.trim()}`);
  const samples = stdout.trim().split('\n');
  assert.equal(samples.length,5);
  for (const line of samples) {
    const {attempt,cost,registrationCost} = JSON.parse(line);
    if (costs[attempt]) assert.deepEqual(registrationCost,costs[attempt]);
    assert.deepEqual(cost, usage[attempt], '正式汇总与回环网关及 D1 的读写计量不符');
  }
  assert.equal(warm.length, 25);
  t.diagnostic('批量、逐项、恢复批量的登记与探针预检成本 ' + JSON.stringify(costs));
  t.diagnostic('逐项模式额外分流成本（已计入逐项总量）' + JSON.stringify(redirects));
  assert.deepEqual(singles, new Set(warm.map(item => item.store_hash)), '关闭批量后每条暖路径应实际逐项复核');
  for (const n of [2,4]) {
    assert.ok(costs[n].worker < costs[3].worker);
    assert.ok(costs[n].written < costs[3].written);
  }
  await checkRegistration(t, {...service, mode}, warmIdentity, warm, registration);
  assert.equal(pending, 0);
  assert.ok(advanced, '一批预检受阻时，独立的基础依赖仍应推进');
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
  // 独立代理先收到签名不匹配的真实索引，然后正常启动。没有新查询的启动阶段
  // 只提供一次从当前游标追赶的机会，防止就绪探测重复加载元数据。
  let damaged = false;
  const cursors = new Set();
  const gateway = await endpoint(t, async (req, res) => {
    let payload = '';
    for await (const chunk of req) payload += chunk;
    if (req.url === '/v1/changes') {
      const {after} = JSON.parse(payload);
      if (cursors.has(after)) return res.writeHead(429).end();
      cursors.add(after);
    }
    const upstream = request(url + req.url, {method:req.method, headers:req.headers}, async response => {
      let body = '';
      for await (const chunk of response) body += chunk;
      if (!damaged && req.url === '/v1/index' && response.statusCode === 200) {
        const page = JSON.parse(body);
        page.entries[0].nar_size++;
        body = JSON.stringify(page);
        damaged = true;
      }
      res.writeHead(response.statusCode).end(body);
    });
    upstream.end(payload);
  });
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--build-notifications'], {
    env: {
      ...process.env, TEST_STARTUP_GATEWAY: gateway, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: url,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
  assert.ok(damaged && cursors.size, '应拒绝已损坏的索引并追赶有效的增量');
});

test('平台收尾签发加密回执，整轮统一续期，失败重跑只沿用原输入及来源尝试的有效回执', async t => {
  const service = await fixture(t);
  const { secret, trustedKey, issuer, url, requestToken, claims } = service;
  const { mode } = await administrator(t, service);
  const reads = [];
  let isolated;
  let confirmed = [];
  const repeated = new Set();
  let time, lost = false, switched = false, rechecked = false;
  const interrupted = new Map();
  const gateway = await endpoint(t, async (req,res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    if (claims.run_attempt === '10') reads.push(req.url);
    // 代理收尾时可以同步增量、提交探针。已成功裁定的官方和私有路径无需再次登记。
    if (['/v1/prepare', '/v1/batch', '/v1/reuse', '/v1/publish', '/v1/official'].includes(req.url)) {
      for (const hash of confirmed) if (body.includes(hash)) repeated.add(hash);
    }
    if (['/v1/freeze','/v1/verify'].includes(req.url)) {
      assert.deepEqual(Object.keys(JSON.parse(body)).sort(), ['digest','identity','renewed_at','round']);
      assert.doesNotMatch(body, /private-input|nix\/store|fixture-secret/);
    }
    const headers = {...req.headers};
    if (time) headers['x-test-time'] = time;
    if (req.url === '/v1/repair') {
      const {report} = JSON.parse(body);
      if (report.operation.isolate) isolated = report;
    }
    if (claims.device && ['/v1/repair','/v1/retries'].includes(req.url)) headers.authorization = 'Bearer nco1_' + 'a'.repeat(43);
    const forward = request(url + req.url, {method:req.method,headers}, async response => {
      // 甲发完正文，乙先发布。切到逐项后才让甲遇到正文响应丢失，回执仍须保留甲的上传。
      if (claims.run_attempt === '13' && response.statusCode === 200) {
        if (req.url === '/v1/publish' && JSON.parse(body).entry.name === 'competing') {
          await mode('single');
          switched = true;
        }
        if (switched && req.url === '/v1/prepare' && JSON.parse(body).fingerprint.includes('-competing')) {
          rechecked = true;
        }
      }
      // 截断真实 D1 的成功响应。在丢弃批量和逐项回复前分别关闭和恢复批量。
      const batch = claims.run_attempt === '2' && req.url === '/v1/reuse';
      const single = claims.run_attempt === '7' && req.url === '/v1/prepare';
      const close = claims.run_attempt === '2' && ['/v1/publish-close','/v1/renew'].includes(req.url);
      if ((batch || single || close) && response.statusCode === 200) {
        let result = '';
        for await (const chunk of response) result += chunk;
        const previous = interrupted.get(req.url);
        const committed = close || (batch ? JSON.parse(result).some(item => item.Ok?.published) : JSON.parse(result).published);
        if (!previous && committed) {
          interrupted.set(req.url, {body,result});
          if (batch) await mode('single');
          if (single || req.url === '/v1/renew') await mode('batch');
          return res.destroy();
        }
        if (previous && (close || previous.body === body)) {
          assert.equal(previous.body, body);
          if (req.url !== '/v1/publish-close') assert.equal(previous.result, result);
          assert.equal(JSON.parse(response.headers['x-nixcache-d1']).written, 0);
          previous.replayed = true;
        }
        return res.writeHead(200,{'x-nixcache-d1':response.headers['x-nixcache-d1']}).end(result);
      }
      if (!lost && req.url === '/v1/freeze' && response.statusCode === 200) {
        lost = true;
        response.resume();
        return res.destroy();
      }
      res.writeHead(response.statusCode,{'x-nixcache-d1':response.headers['x-nixcache-d1']});
      response.pipe(res);
    });
    forward.end(body);
  });
  const rounds = await endpoint(t, async (req,res) => {
    const [, attempt, clock, , role] = req.url.split('/');
    if (attempt === '7') await mode('single');
    if (attempt === '14') await mode('batch');
    time = clock;
    claims.run_attempt = attempt;
    claims.run_id = role ? '456' : '123';
    const name = ['wrong-purpose','device'].includes(role) ? 'repair' : (role || 'build');
    claims.workflow_ref = 'example/ci/.github/workflows/' + name + '.yml@refs/heads/main';
    claims.event_name = name === 'build' ? 'repository_dispatch' : name === 'backup' ? 'workflow_dispatch' : 'workflow_run';
    claims.device = role === 'device';
    delete claims.aud;
    if (role === 'wrong-purpose') claims.aud = 'nixcache:verify:invalid';
    confirmed = req.url.split('/')[3]?.split(',') ?? [];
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
  assert.ok(rechecked, '正文响应丢失后应在切换后的逐项模式核对另一方的发布');
  for (const path of ['/v1/reuse','/v1/prepare','/v1/publish-close','/v1/renew']) {
    assert.ok(interrupted.has(path), '未截断已提交的响应 ' + path);
    assert.ok(interrupted.get(path).replayed, '切换后未重放 ' + path);
  }
  assert.ok(isolated, '未收到已确认缺失的归档');
  const {entry} = isolated.archive;
  const {stdout} = await execute('nix', [
    '--extra-experimental-features', 'nix-command', 'hash', 'convert', '--to', 'nix32', entry.narinfo_meta.nar_hash,
  ]);
  await checkIsolated({...service, mode}, isolated, trustedKey, stdout.trim());
  assert.equal(repeated.size, 0, '收尾重复登记了已取得有效裁定的路径');
  assert.deepEqual([...new Set(reads)], ['/v1/verify'], '验收重试只能查询首次冻结记录');
});

async function checkObservation(t, field) {
  const { secret, trustedKey, issuer, url, requestToken, claims } = await fixture(t);
  // 只破坏甲首次收到的保留依据或清单摘要。索引仍有正确的签名条目，回执须向 Worker 补证。
  let damaged = false;
  const gateway = await endpoint(t, (req,res) => {
    const upstream = request(url + req.url, {method:req.method,headers:req.headers}, async response => {
      let body = '';
      for await (const chunk of response) body += chunk;
      if (!damaged && req.url === '/v1/batch' && response.statusCode === 200) {
        const batch = JSON.parse(body);
        for (const {Ok} of batch) {
          if (Ok?.published?.entry?.name === 'private-observed') {
            if (field === 'retain_until') Ok.published.retain_until = 0;
            else Ok.published.manifest_digest = field === 'manifest_digest'
              ? Ok.published.entry.nar_digest : 'sha256:' + '0'.repeat(64);
            damaged = true;
          }
        }
        body = JSON.stringify(batch);
      }
      res.writeHead(response.statusCode).end(body);
    });
    req.pipe(upstream);
  });
  // 每次换一轮，让隔离 Store 的探针在宿主机上确实不存在。
  claims.run_id = String(Date.now());
  const rounds = await endpoint(t, (req,res) => {
    claims.run_attempt = req.url.slice(1);
    res.end();
  });
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--measure'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: gateway, TEST_ROUNDS: rounds, TEST_OBSERVATION_RUN: claims.run_id,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
  assert.ok(damaged, '应实际模拟一次不完整的发布依据');
}

for (const [field, label] of [
  ['retain_until', '保留期限'], ['manifest_digest', '受控清单摘要'], ['other_manifest', '同一正文的清单身份'],
]) {
  test(`从独立 Store 核对${label}异常时的补证、同轮跨机复制与下一轮复用`, t => checkObservation(t, field));
}

test('暖平台只登记一次，完全命中、少量变化和失败均由原快照统一检查，缺失留待独立修复', async t => {
  const service = await fixture(t);
  const { secret, trustedKey, issuer, url, requestToken, claims } = service;
  const samples = new Map();
  let sealed, held, overlapped = false, fault, seen, pending, requests;
  const rounds = await endpoint(t, async (req, res) => {
    if (req.url === '/release') {
      pending.resolve();
      return res.end(String(requests));
    }
    if (req.url.startsWith('/index/')) {
      requests = 0;
      fault = req.url.split('/').at(-1);
      seen = new Set();
      return res.end();
    }
    if (req.url === '/receipt') {
      if (req.method === 'GET') return res.end(sealed);
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      sealed = Buffer.concat(chunks);
      assert.ok(!sealed.includes('/nix/store/') && sealed.includes('nixcache-artifact-v1'));
      return res.writeHead(201).end();
    }
    claims.run_attempt = req.url.slice(1);
    samples.set(+claims.run_attempt, {platform:0, round:0, checks:[], closed:false});
    res.end();
  });
  const gateway = await endpoint(t, async (req, res) => {
    let text = '';
    for await (const chunk of req) text += chunk;
    const sample = samples.get(+claims.run_attempt);
    if (req.url === '/v1/publish-close') sample.closed = true;
    const injected = fault && claims.run_attempt === '2';
    if (!injected) {
      if (sample.closed) sample.round++;
      else sample.platform++;
    }
    const body = JSON.parse(text);
    if (['/v1/reuse', '/v1/batch', '/v1/prepare'].includes(req.url)) {
      for (const item of body.items ?? [body]) {
        const {store_hash} = item.prepare ?? item;
        if (store_hash) sample.checks.push(store_hash);
      }
    }
    const headers = {...req.headers};
    const index = injected && req.url === '/v1/index';
    if (index) {
      requests++;
      // 用真实 D1 分页。扣住一页响应，证明互不依赖的范围可以同时读取。
      text = JSON.stringify({...body, limit:1});
      headers['content-length'] = Buffer.byteLength(text);
    }
    const upstream = request(url + req.url, {method:req.method, headers}, async response => {
      let result = '';
      for await (const chunk of response) result += chunk;
      if (index && body.after) {
        if (fault === 'error') {
          // 仅当客户端已计入另一页的失败，才放行在途的正常响应。
          if (pending) return res.writeHead(503).end();
          pending = Promise.withResolvers();
          await pending.promise;
        }
        const page = JSON.parse(result);
        if (fault === 'key') page.public_key = 'other';
        if (fault === 'stale') page.next = body.after;
        // 两路越界重叠时，即使仅一页篡改了条目的名称，内容也不能被另一页覆盖。
        if (fault === 'conflict') {
          for (const entry of page.entries) {
            const key = entry.narinfo_meta.store_path;
            if (seen.has(key)) entry.name += '-changed';
            seen.add(key);
          }
        }
        result = JSON.stringify(page);
        if (fault === 'none') {
          if (!held) {
            held = Promise.withResolvers();
            const deadline = setTimeout(() => held.resolve(), 5000);
            await held.promise;
            clearTimeout(deadline);
            held.closed = true;
          } else if (!held.closed) {
            overlapped = true;
            held.resolve();
          }
        }
      }
      if (!injected && req.url === '/v1/renew') {
        sample.identity = body.identity;
        sample.renewedAt = JSON.parse(result);
      }
      res.writeHead(response.statusCode).end(result);
    });
    upstream.end(text);
  });
  const {stdout} = await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--warm-round'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: gateway, TEST_ROUNDS: rounds,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
  assert.ok(overlapped, '关轮后生产索引的独立范围不应串行等待');
  for (const line of stdout.trim().split('\n')) {
    const row = JSON.parse(line);
    const {platform,round,checks,identity,renewedAt} = samples.get(row.attempt);
    const unique = new Set(checks);
    t.diagnostic(JSON.stringify({...row, platformRequests:platform, roundRequests:round, preflights:checks.length}));
    assert.equal(unique.size, row.outcomes);
    assert.equal(checks.length, unique.size, '已有有效登记不能重复预检');
    if (row.scenario === 'missing') {
      // 使用独立的读请求检查已生效的发布、旧依赖与整轮续期。读回不计入验收用量。
      const lookup = access(service, identity);
      for (const store_hash of unique) {
        const {value} = await lookup('lookup', 'read', {identity, store_hash});
        assert.equal(value.retained_at, renewedAt);
      }
    }
  }
});

test('图外运行引用只读补证，复验完整内容和官方签名后才能登记', async t => {
  const {secret,trustedKey,issuer,url,requestToken,claims} = await fixture(t);
  const rounds=await endpoint(t,(req,res)=>{
    claims.run_attempt=req.url.slice(1);
    res.end();
  });
  let proofs=0;
  const checks=[];
  const gateway=await endpoint(t,async(req,res)=>{
    let text='';
    for await (const chunk of req) text+=chunk;
    const payload=JSON.parse(text);
    const result=await new Promise((resolve,reject)=>{
      const send=request(url+req.url,{method:'POST',headers:req.headers},async response=>{
        let body='';
        for await (const chunk of response) body+=chunk;
        resolve({status:response.statusCode,body});
      });
      send.on('error',reject);
      send.end(text);
    });
    if(req.url==='/v1/proofs') {
      assert.deepEqual(Object.keys(payload).sort(),['hashes','identity']);
      proofs++;
      if(claims.run_attempt==='4'){
        const evidence=JSON.parse(result.body);
        evidence[0].signature='invalid';
        result.body=JSON.stringify(evidence);
      }
    }
    if (claims.run_attempt!=='1' && req.url==='/v1/reuse' &&
        payload.items.some(item=>item.fingerprint.includes('-libSystem-B;'))) checks.push(claims.run_attempt);
    res.writeHead(result.status).end(result.body);
  });
  await execute('python3',['test/cache-e2e.py',process.env.NIXCACHE_BIN,'--stream-proofs'],{env:{
    ...process.env,ACTIONS_ID_TOKEN_REQUEST_URL:issuer+'/token?api-version=2',
    ACTIONS_ID_TOKEN_REQUEST_TOKEN:requestToken,TEST_METADATA:gateway,TEST_ROUNDS:rounds,
    TEST_SIGNING_KEY:secret,TEST_PUBLIC_KEY:trustedKey,
  }});
  assert.ok(proofs>=3);
  assert.deepEqual(checks,['2'],'有效证明只允许匹配的官方内容进入预检');
});
