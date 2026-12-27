// 只使用临时密钥、本地 Worker 和回环归档服务。测试二进制缺少测试端口时会拒绝运行。
import { execFile } from 'node:child_process';
import { glob, mkdtemp, readFile, rm } from 'node:fs/promises';
import { request } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import test from 'node:test';
import { promisify } from 'node:util';
import { endpoint, localMetadata } from './metadata-fixture.mjs';

const execute = promisify(execFile);

test('构建与回收身份相互隔离，过期后只删除无存活引用的受控归档', async t => {
  const root = await mkdtemp(join(tmpdir(), 'retention-'));
  t.after(() => rm(root, { recursive: true }));
  const secret = join(root, 'secret');
  const pub = join(root, 'public');
  await execute('nix-store', ['--generate-binary-cache-key', 'gc-1', secret, pub]);
  const trustedKey = (await readFile(pub, 'utf8')).trim();
  const repo = 'fixture/local-cache';
  const { issuer, url, claims, requestToken, state } = await localMetadata(t, { repo, trustedKey });
  let time, fault;
  // 保留原始 Host，使 OIDC 绑定的服务地址不变。
  const gateway = await endpoint(t, async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    const json = JSON.parse(body);
    if (fault === 'fail-record' && json.operation?.record) return res.writeHead(503).end();
    if (fault === 'wrong-size' && json.operation?.confirm) {
      json.operation.confirm[0].compressed_size += 1;
      body = JSON.stringify(json);
    }
    const headers = { ...req.headers, 'content-length': Buffer.byteLength(body) };
    if (time) headers['x-test-time'] = time;
    const forward = request(url + req.url, { method: req.method, headers }, response => {
      res.writeHead(response.statusCode);
      response.pipe(res);
    });
    forward.end(body);
  });
  const control = await endpoint(t, async (req, res) => {
    // 官方没有测试私钥。在独立 D1 为 GC 预置已确认的官方节点，发布和读取仍走真实接口。
    if (req.url.startsWith('/seed-official/')) {
      const [, , path, reference] = req.url.split('/');
      const files = await Array.fromAsync(glob('**/*.sqlite', { cwd: state, withFileTypes: true }));
      const file = files.find(f => f.name !== 'metadata.sqlite' && f.parentPath.includes('/d1/'));
      const db = new DatabaseSync(join(file.parentPath, file.name));
      const entry = {narinfo_meta:{store_path:'/nix/store/' + path,references:[reference]}};
      db.prepare('INSERT INTO official_substitutes (store_hash, entry, fingerprint) VALUES (?,?,?)')
        .run(path.slice(0,32),JSON.stringify(entry),'fixture');
      db.close();
      return res.end();
    }
    const [, run, role, at] = req.url.split('/');
    time = at;
    fault = role;
    for (const key of Object.keys(claims)) delete claims[key];
    claims.run_id = run;
    if (time) Object.assign(claims, { iat: +time, nbf: +time, exp: +time + 300 });
    if (role !== 'build') {
      claims.workflow_ref = 'example/ci/.github/workflows/gc.yml@refs/heads/main';
      claims.event_name = role === 'manual' ? 'workflow_dispatch' : 'schedule';
    }
    if (role === 'report') claims.workflow_ref = 'example/ci/.github/workflows/report.yml@refs/heads/main';
    if (role === 'wrong-purpose') claims.aud = 'nixcache:read:invalid';
    res.end();
  });
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--retention'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: gateway, TEST_CONTROL: control,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
});
