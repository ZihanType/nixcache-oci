// 安装和复用都以当前 Action 的发行清单为准。
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { constants, createReadStream } from 'node:fs';
import { access, appendFile, chmod, mkdir, mkdtemp, open, readFile, rm, stat } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { target as checkTarget } from './release.mjs';

// 为单个下载及其响应体保留两分钟预算。
const downloadTimeout = 120_000;
const platforms = {
  'linux-x64': 'x86_64-linux',
  'linux-arm64': 'aarch64-linux',
  'darwin-arm64': 'aarch64-darwin',
};

async function matches(path, expected) {
  if (!path) return false;
  try {
    if (!(await stat(path)).isFile()) return false;
    await access(path, constants.X_OK);
    const hash = createHash('sha256');
    for await (const chunk of createReadStream(path)) hash.update(chunk);
    return 'sha256-' + hash.digest('base64') === expected;
  } catch {
    // PATH 中的文件可能已被移走或不可读，改为下载独立副本。
    return false;
  }
}

function verifyVersion(path, release) {
  const result = spawnSync(path, ['--version'], {
    env: { PATH: process.env.PATH }, encoding: 'utf8', timeout: downloadTimeout,
  });
  assert.ok(result.status === 0 && result.stdout.trim() === 'nixcache ' + release, '原生工具版本不符');
}

async function download(target, release) {
  const root = resolve(process.env.RUNNER_TEMP || tmpdir(), 'nixcache-bin-install');
  await mkdir(root, { recursive: true });
  const directory = await mkdtemp(join(root, 'binary-'));
  const bin = join(directory, 'bin');
  try {
    await mkdir(bin);
    const response = await fetch(target.url, { signal: AbortSignal.timeout(downloadTimeout) });
    assert.ok(response.ok, '发行产物下载失败：HTTP ' + response.status);
    const hash = createHash('sha256');
    const path = join(bin, 'nixcache');
    const file = await open(path, 'wx', 0o600);
    try {
      for await (const chunk of response.body) {
        hash.update(chunk);
        await file.writeFile(chunk);
      }
    } finally {
      await file.close();
    }
    assert.equal('sha256-' + hash.digest('base64'), target.hash, 'nixcache 的 SHA-256 校验失败');
    await chmod(path, 0o755);
    verifyVersion(path, release);
    return bin;
  } catch (error) {
    await rm(directory, { recursive: true, force: true });
    throw error;
  }
}

async function install(existing) {
  const platform = `${process.platform}-${process.arch}`;
  const system = platforms[platform];
  assert.ok(system, '不支持的预编译工具平台：' + platform);
  const manifest = JSON.parse(await readFile(new URL('../../release-manifest.json', import.meta.url), 'utf8'));
  const target = checkTarget(manifest, 'nixcache-' + system, manifest.nixcache?.[system]);

  const reuse = await matches(existing, target.hash);
  if (reuse) verifyVersion(existing, manifest.release);
  const bin = reuse ? dirname(resolve(existing)) : await download(target, manifest.release);
  assert.doesNotMatch(bin, /[\r\n]/, '工具目录不能包含换行符');
  if (!reuse && process.env.GITHUB_PATH) await appendFile(process.env.GITHUB_PATH, bin + '\n');
  if (process.env.GITHUB_OUTPUT) {
    await appendFile(process.env.GITHUB_OUTPUT, `installed=${!reuse}\nbin-path=${bin}\n`);
  }
  console.log(`已${reuse ? '复用' : '安装'} nixcache（${system}，${manifest.version}）`);
}

try {
  await install(process.argv[2]);
} catch (error) {
  console.error('::error::' + error.message);
  process.exitCode = 1;
}
