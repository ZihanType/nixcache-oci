// 每个样本在隔离的本地服务上运行，成功时必须留下可复核的回执和冻结快照。
import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {cp, mkdir, mkdtemp, readFile, readdir, rm, symlink, writeFile} from 'node:fs/promises';
import {request} from 'node:http';
import {tmpdir} from 'node:os';
import {dirname, join} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {promisify} from 'node:util';
import {endpoint, localMetadata} from './metadata-fixture.mjs';

const [output, worker, binary, seed, size, change, latency] = process.argv.slice(2);
const calls = [];
const keyDir = dirname(output);
const trustedKey = (await readFile(join(keyDir, 'public'), 'utf8')).trim();
const staging = seed === '-';
const teardown = [];
const t = {after:fn => teardown.unshift(fn)};
const directory = await mkdtemp(join(tmpdir(), 'bench-'));
try {
  // 隔离每份 Vite 输出和迁移，旧版与候选版共用同一个测试计量适配器。
  const cwd = join(directory, 'crates/nixcache-worker');
  const modules = join(cwd, 'node_modules');
  await mkdir(modules, {recursive:true});
  for (const name of ['build','migrations','cloudflare.config.ts','package.json','package-lock.json']) {
    await cp(join(worker, name), join(cwd, name), {recursive:true});
  }
  for (const name of await readdir(join(worker, 'node_modules'))) {
    if (!name.startsWith('.') || name === '.bin') await symlink(join(worker, 'node_modules', name), join(modules, name));
  }
  await cp('crates/nixcache-worker/vite.config.ts', join(cwd, 'vite.config.ts'));
  await cp('test/metadata-jwks.mjs', join(directory, 'test/metadata-jwks.mjs'));
  const restore = staging ? {saveState:join(output, 'state')} : {
    database:await readFile(join(seed,'database'),'utf8'), restoreState:join(seed,'state'),
  };
  const {issuer, url, requestToken, claims, database} = await localMetadata(t, {
    cwd, trustedKey, repo:'fixture/local-cache', ...restore,
  });
  await writeFile(join(output, 'database'), database);
  claims.run_id = await readFile(join(keyDir, 'run-id'), 'utf8');
  claims.run_attempt = staging ? '1' : '2';
  let sealed;
  const rounds = await endpoint(t, async (req,res) => {
    if (req.method === 'GET') return res.end(sealed);
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    sealed = Buffer.concat(chunks);
    assert.ok(!sealed.includes('/nix/store/') && sealed.includes('nixcache-artifact-v1'));
    res.writeHead(201).end();
  });
  const gateway = await endpoint(t, async (req,res) => {
    const start = Date.now();
    if (+latency) await delay(+latency);
    const headers = {...req.headers, 'x-test-usage':'benchmark'};
    const upstream = request(url + req.url, {method:req.method, headers}, response => {
      const cost = JSON.parse(response.headers['x-test-usage'] ?? 'null');
      calls.push({start, end:Date.now(), route:req.url, status:response.statusCode, cost});
      if (response.headers['x-nixcache-d1']) res.setHeader('x-nixcache-d1', response.headers['x-nixcache-d1']);
      res.writeHead(response.statusCode);
      response.pipe(res);
    });
    upstream.on('error', () => res.destroy());
    req.pipe(upstream);
  });
  await promisify(execFile)('python3', ['test/cache-e2e.py', binary, '--benchmark'], {
    env: {
      PATH:process.env.PATH, TMPDIR:process.env.TMPDIR, HOME:directory, TEST_RUN:claims.run_id,
      ACTIONS_ID_TOKEN_REQUEST_URL:issuer + '/token?api-version=2', ACTIONS_ID_TOKEN_REQUEST_TOKEN:requestToken,
      TEST_METADATA:gateway, TEST_ROUNDS:rounds, TEST_KEY_DIR:keyDir, TEST_PUBLIC_KEY:trustedKey,
      TEST_OUTPUT:output, TEST_SIZE:size, TEST_CHANGE:change, TEST_LATENCY:latency, TEST_SEED:seed,
    },
  });
  assert.ok(calls.length && calls.every(call => call.cost && Number.isInteger(call.cost.queries)));
} finally {
  await writeFile(join(output,'worker.json'), JSON.stringify(calls));
  for (const cleanup of teardown) await cleanup();
  await rm(directory, {recursive:true, force:true});
}
const sample = JSON.parse(await readFile(join(output, 'sample.json')));
assert.equal(sample.paths, +size);
assert.equal(sample.uploaded, +size * change / 100 + 1, '真实上传包含独立探针');
assert.equal(sample.verify.level, 'light');
assert.equal(sample.verify.complete, true);
