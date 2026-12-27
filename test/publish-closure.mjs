// 真实 Nix、回环 GHCR 与独立的本地 Worker。发布作业退出后测试进程只保留临时环境。
import { execFile } from 'node:child_process';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { promisify } from 'node:util';
import { endpoint, localMetadata } from './metadata-fixture.mjs';

const execute = promisify(execFile);

test('私有依赖就绪前不可读，同轮其他作业可接手发布闭包', async t => {
  const root = await mkdtemp(join(tmpdir(), 'closure-'));
  t.after(() => rm(root, { recursive: true }));
  const secret = join(root, 'secret');
  const pub = join(root, 'public');
  await execute('nix-store', ['--generate-binary-cache-key', 'publish-1', secret, pub]);
  const trustedKey = (await readFile(pub, 'utf8')).trim();
  const repo = 'fixture/nixcache-oci-retention-test-123-1';
  const { issuer, url, claims, requestToken } = await localMetadata(t, { repo, trustedKey });
  claims.run_id = '123';
  const rounds = await endpoint(t, (req, res) => {
    const [, run, attempt] = req.url.split('/');
    claims.run_id = run;
    claims.run_attempt = attempt;
    res.end();
  });
  await execute('python3', ['test/cache-e2e.py', process.env.NIXCACHE_BIN, '--publish-closure'], {
    env: {
      ...process.env, ACTIONS_ID_TOKEN_REQUEST_URL: issuer + '/token?api-version=2',
      ACTIONS_ID_TOKEN_REQUEST_TOKEN: requestToken, TEST_METADATA: url, TEST_ROUNDS: rounds,
      TEST_SIGNING_KEY: secret, TEST_PUBLIC_KEY: trustedKey,
    },
  });
});
