// 用真实 cf、Vite、Wasm 和本地 D1，只在外部签发及公钥查询边界模拟 GitHub。
import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { generateKeyPairSync, randomUUID, sign } from 'node:crypto';
import { once } from 'node:events';
import { cp, mkdtemp, rm, symlink } from 'node:fs/promises';
import { createServer, request } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';

const encode = value => Buffer.from(JSON.stringify(value)).toString('base64url');
const buildWorkflow = 'example/ci/.github/workflows/build.yml@refs/heads/main';
const requestToken = 'private-job-request-token';

export async function endpoint(t, handler) {
  const service = createServer(handler);
  service.listen(0, '127.0.0.1');
  await once(service, 'listening');
  t.after(() => service.close());
  return 'http://127.0.0.1:' + service.address().port;
}

export function receiptService(t) {
  let sealed;
  return endpoint(t, async (req,res) => {
    if (req.method === 'GET') return res.end(sealed);
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    sealed = Buffer.concat(chunks);
    assert.ok(!sealed.includes('/nix/store/') && sealed.includes('nixcache-artifact-v1'));
    res.writeHead(201).end();
  });
}

export function measurementGateway(t, url, calls, latency) {
  return endpoint(t, async (req,res) => {
    // 响应丢失时 Worker 可能已经写入。保留该次尝试，缺少计量时由样本入口排除整格。
    const call = { start:Date.now(), end:null, route:req.url, status:null, cost:null };
    calls.push(call);
    if (latency) await delay(latency);
    const headers = {...req.headers, 'x-test-usage':'benchmark'};
    const upstream = request(url + req.url, {method:req.method, headers}, response => {
      call.end = Date.now();
      call.status = response.statusCode;
      try {
        call.cost = JSON.parse(response.headers['x-test-usage'] ?? 'null');
      } catch {
        // 头部不可解析时仍转发真实响应，计量保留未知。
      }
      if (response.headers['x-nixcache-d1']) res.setHeader('x-nixcache-d1', response.headers['x-nixcache-d1']);
      res.writeHead(response.statusCode);
      response.on('error', () => res.destroy());
      response.pipe(res);
    });
    upstream.on('error', () => {
      call.end ??= Date.now();
      res.destroy();
    });
    req.pipe(upstream);
  });
}

export async function localMetadata(t, {
  sources = [], trustedKey = '', repo = 'example/production', deferMigration, workflow = buildWorkflow,
  cwd = resolve(import.meta.dirname, '../crates/nixcache-worker'), database = randomUUID(),
  restoreState, saveState,
} = {}) {
  const cf = join(cwd, 'node_modules/.bin/cf');
  const state = await mkdtemp(join(tmpdir(), 'nixcache-d1-'));
  let worker;
  t.after(async () => {
    if (worker?.exitCode === null && worker.signalCode === null) {
      process.kill(-worker.pid, 'SIGTERM');
      await once(worker, 'exit');
    }
    // 只在本地开发服务完全退出后保存副本，确保 WAL 和库文件来自同一时刻。
    if (saveState) await cp(state, saveState, {recursive:true});
    await rm(state, { recursive: true, force: true, maxRetries: 3 });
  });
  if (restoreState) await cp(restoreState, state, {recursive:true});
  const { privateKey, publicKey } = generateKeyPairSync('rsa', { modulusLength: 2048 });
  const key = { ...publicKey.export({ format: 'jwk' }), kid: 'test', alg: 'RS256', use: 'sig' };
  const claims = {};
  const issuer = await endpoint(t, (req, res) => {
    if (req.headers.authorization !== 'Bearer ' + requestToken) return res.writeHead(401).end();
    const now = Math.floor(Date.now() / 1000);
    const header = encode({ alg: 'RS256', typ: 'JWT', kid: key.kid });
    const payload = encode({
      iss: 'https://token.actions.githubusercontent.com',
      aud: new URL(req.url, 'http://localhost').searchParams.get('audience'),
      iat: now, nbf: now, exp: now + 300, run_id: '321', run_attempt: '1',
      repository: 'example/ci', workflow_ref: workflow, ref: 'refs/heads/main',
      event_name: 'repository_dispatch', ...claims,
    });
    const signed = header + '.' + payload;
    const signature = sign('sha256', Buffer.from(signed), privateKey);
    if (claims.tamper) signature[0] ^= 1;
    res.end(JSON.stringify({ value: signed + '.' + signature.toString('base64url') }));
  });
  // 仅传递开发工具依赖的变量。真实作业凭据、Cloudflare 环境和用户配置不进入模拟服务。
  const env = {
    PATH: process.env.PATH, TMPDIR: process.env.TMPDIR, HOME: state, CI: 'true',
    NIXCACHE_TEST_STATE: state, NIXCACHE_TEST_JWKS: JSON.stringify({ keys: [key] }),
    NIXCACHE_D1_ID: database, NIXCACHE_WORKFLOW_REF: workflow, NIXCACHE_REPO: repo,
    NIXCACHE_REPAIR_WORKFLOW_REF: 'example/ci/.github/workflows/repair.yml@refs/heads/main',
    NIXCACHE_GC_WORKFLOW_REF: 'example/ci/.github/workflows/gc.yml@refs/heads/main',
    NIXCACHE_BACKUP_WORKFLOW_REFS: JSON.stringify(['gc', 'backup', 'deploy']
      .map(name => 'example/ci/.github/workflows/' + name + '.yml@refs/heads/main')),
    NIXCACHE_REPORT_WORKFLOW_REF: 'example/ci/.github/workflows/report.yml@refs/heads/main',
    NIXCACHE_SOURCE_REFS: JSON.stringify(sources), NIXCACHE_PUBLIC_KEY: trustedKey,
  };
  const migrate = (directory = cwd) => promisify(execFile)(cf, [
    'd1', 'migrations', 'apply', database, '--local', '--persist-to', state,
  ], { cwd:directory, env });
  if (deferMigration) {
    // 在独立副本上创建待升级的 D1，不改动当前工作树中 cf 使用的迁移目录。
    const initial = await mkdtemp(join(state, 'initial-'));
    for (const name of ['node_modules','build']) await symlink(join(cwd,name), join(initial,name));
    for (const name of ['cloudflare.config.ts','package.json','migrations']) {
      await cp(join(cwd,name), join(initial,name), {
        recursive:true, filter:path => path !== join(cwd,'migrations',deferMigration),
      });
    }
    await migrate(initial);
  } else if (!restoreState) {
    await migrate();
  }
  const socket = createServer();
  socket.listen(0, '127.0.0.1');
  await once(socket, 'listening');
  const port = socket.address().port;
  socket.close();
  const url = 'http://127.0.0.1:' + port;
  worker = spawn(cf, ['dev', '--mode', 'test', '--', '--port', String(port)],
    { cwd, env, detached: true, stdio: ['ignore', 'pipe', 'pipe'] });
  let startup = '';
  for (const pipe of [worker.stdout, worker.stderr]) pipe.on('data', chunk => { startup += chunk; });
  const deadline = Date.now() + 30_000;
  while (worker.exitCode === null && Date.now() < deadline) {
    const ready = await fetch(url + '/v1/index').catch(() => null);
    if (ready) {
      await ready.body?.cancel();
      return { claims, issuer, url, requestToken, state, database, cwd, cf, env, migrate };
    }
    await delay(100);
  }
  throw new Error('本地元数据服务未能启动\n' + startup);
}
