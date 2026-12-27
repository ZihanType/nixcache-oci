// 每轮单独启动 Worker、迁移空 D1，重新签发临时作业身份。只共享固定输入和模拟生产归档。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { promisify } from 'node:util';
import { endpoint, localMetadata } from './metadata-fixture.mjs';

const execute = promisify(execFile);
const workflow = 'example/ci/.github/workflows/cold-nix-cache.yml@refs/heads/main';

test('独立空索引的两次冷构建固定相同提交和锁文件，完整恢复只用本轮选定的来源', async t => {
  const root = await realpath(await mkdtemp(join(tmpdir(),'cold-')));
  t.after(() => rm(root,{recursive:true}));
  const source = join(root,'input');
  await mkdir(source);
  const env = {PATH:process.env.PATH, TMPDIR:process.env.TMPDIR, HOME:root, GIT_CONFIG_NOSYSTEM:'1'};
  const git = async (...args) => (await execute('git',args,{cwd:source,env})).stdout.trim();
  await git('init','--quiet');
  await writeFile(join(source,'flake.lock'),'{"nodes":{"root":{}},"root":"root","version":7}\n');
  // macOS 不支持在改根 Store 中启动构建器。外部替代源只提供这四份公开固定输出。
  await writeFile(join(source,'default.nix'),`
    { official }: map (name: builtins.derivation {
      input = builtins.storePath official;
      inherit name;
      system = builtins.currentSystem;
      builder = "/bin/sh";
      args = [ "-c" "printf %s $name > $out" ];
      outputHashMode = "flat";
      outputHashAlgo = "sha256";
      outputHash = builtins.hashString "sha256" name;
    }) [ "same" "needs-manifest" "needs-body" "new-body" ]
  `);
  await git('add','flake.lock','default.nix');
  await git('-c','user.name=Fixture','-c','user.email=test@example.org','commit','-qm','固定离线输入');
  const revision = await git('rev-parse','HEAD');
  const hash = createHash('sha256').update(await readFile(join(source,'flake.lock'))).digest('hex');
  const archive = join(root,'archive');
  await mkdir(archive);
  const productionReads = [];
  const deniedRequests = [];
  const denied = new Set();
  let fault;
  const origin = await endpoint(t,async (req,res) => {
    const key = req.url.match(/^\/v2\/fixture\/live\/nix-cache\/(?:blobs\/(sha256:[a-f0-9]{64})|manifests\/(nixcache-nar-[a-f0-9]{64}))$/);
    if (!key || !['GET','HEAD'].includes(req.method) || req.headers.authorization !== 'Bearer digest-only') {
      deniedRequests.push(req.method);
      return res.writeHead(403).end();
    }
    if (fault) {
      denied.add(fault);
      return res.writeHead(fault).end();
    }
    const name = key[1] || key[2];
    const data = await readFile(join(archive,name)).catch(error => {
      if (error.code !== 'ENOENT') throw error;
    });
    if (!data) return res.writeHead(404).end();
    productionReads.push([req.method,name]);
    res.writeHead(200,{
      'Content-Length':data.length,
      'Docker-Content-Digest':'sha256:' + createHash('sha256').update(data).digest('hex'),
    }).end(req.method === 'HEAD' ? undefined : data);
  });
  for (const [method,part] of [['POST','blobs/uploads/'],['PUT','manifests/test'],['DELETE','manifests/test'],
                               ['GET','tags/list'],['GET','manifests/nixcache-initialized'],['GET','index']]) {
    const result = await fetch(origin + '/v2/fixture/live/nix-cache/' + part,{
      method, headers:{authorization:'Bearer digest-only'},
    });
    assert.equal(result.status,403);
  }
  const noAccess = await fetch(origin + '/v2/fixture/live/nix-cache/blobs/sha256:' + '1'.repeat(64));
  assert.equal(noAccess.status,403);
  deniedRequests.length = 0;
  const databases = new Set();

  for (const [scenario,run] of [['seed','350'], ['A','351'], ['B','352']]) {
    await t.test(scenario,async t => {
      productionReads.length = 0;
      const home = join(root,scenario);
      await mkdir(home);
      const secret = join(home,'key'), pub = join(home,'public');
      await execute('nix-store',['--generate-binary-cache-key','cold-' + scenario + '-1',secret,pub],{env});
      const trustedKey = (await readFile(pub,'utf8')).trim();
      const repo = scenario === 'seed' ? 'fixture/live' : 'fixture/nixcache-cold-' + scenario.toLowerCase() + '-' + run;
      const service = await localMetadata(t,{repo,trustedKey,workflow});
      assert.ok(!databases.has(service.database));
      databases.add(service.database);
      Object.assign(service.claims, {run_id:run, event_name:'workflow_dispatch', workflow_ref:workflow});
      const control = await endpoint(t,(req,res) => {
        fault = {'/denied':403, '/missing':404}[req.url];
        service.claims.workflow_ref = req.url === '/wrong' ? workflow.replace('cold-', 'build-') : workflow;
        res.writeHead(204).end();
      });
      const {stdout} = await execute('python3',['test/cache-e2e.py',process.env.NIXCACHE_BIN,'--cold'],{env:{
        ...env, HOME:home, TEST_RUN:run, TEST_CASE:scenario, TEST_REPO:repo,
        ...(scenario === 'seed' ? {TEST_ARCHIVE:archive} : {}),
        ...(scenario === 'A' ? {TEST_ORIGIN:origin} : {}),
        TEST_SOURCE:source, TEST_INPUT:revision + '-' + hash,
        ...(scenario !== 'seed' ? {TEST_OLD_RECEIPT:join(root,'old.enc')} : {}),
        TEST_CONTROL:control, TEST_METADATA:service.url, TEST_PUBLIC_KEY:trustedKey, TEST_SIGNING_KEY:secret,
        ACTIONS_ID_TOKEN_REQUEST_URL:service.issuer + '/token?api-version=2',
        ACTIONS_ID_TOKEN_REQUEST_TOKEN:service.requestToken,
      }});
      assert.equal(await git('status','--porcelain'),'','构建不得改变固定输入');
      assert.equal(deniedRequests.length,0,'出现越权访问生产源的请求');
      assert.ok(![secret,revision,hash,'/nix/store/','sha256:',service.requestToken].some(word => stdout.includes(word)));
      if (scenario === 'A') {
        assert.ok(productionReads.length);
        assert.deepEqual(denied,new Set([403,404]));
      } else assert.equal(productionReads.length,0);
      t.diagnostic(stdout.trim());
    });
  }
});
