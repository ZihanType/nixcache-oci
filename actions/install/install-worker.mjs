// 核心及校验值来自同一 Action 版本的发行清单，消费者无需编译 Rust。
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { readFile, writeFile, appendFile, mkdtemp, mkdir, rm, rename, access } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const manifest = JSON.parse(await readFile(new URL('../../release-manifest.json', import.meta.url), 'utf8'));
assert.ok(manifest.nixcache, '当前发行清单没有新版 nixcache，无法安装配套 Worker 核心');
const core = manifest['nixcache-worker'];
assert.ok(core?.url && /^sha256-/.test(core.hash), '当前工具发行版尚未包含 Worker 核心');
assert.equal(new URL(core.url).protocol, 'https:');
const directory = await mkdtemp(join(tmpdir(), 'nixcache-worker-'));
try {
  const response = await fetch(core.url, { signal: AbortSignal.timeout(120000) });
  assert.ok(response.ok, 'Worker 核心下载失败：HTTP ' + response.status);
  const bytes = Buffer.from(await response.arrayBuffer());
  const hash = createHash('sha256').update(bytes).digest();
  assert.equal('sha256-' + hash.toString('base64'), core.hash, 'Worker 核心校验失败');
  const archive = join(directory, 'worker.tar.gz');
  await writeFile(archive, bytes);
  execFileSync('tar', ['-xzf', archive, '-C', directory]);
  await access(join(directory, 'build/worker/shim.mjs'));
  const output = resolve(process.env.NIXCACHE_WORKER_OUTPUT ?? 'worker-package');
  await mkdir(output, { recursive: true });
  await rm(join(output, 'build'), { recursive: true, force: true });
  await rename(join(directory, 'build'), join(output, 'build'));
  if (process.env.GITHUB_OUTPUT) await appendFile(process.env.GITHUB_OUTPUT, `digest=${hash.toString('hex')}\nrevision=${manifest.version}\n`);
  console.log('已安装经过校验的 Worker 核心：' + manifest.version);
} finally {
  await rm(directory, { recursive: true, force: true });
}
