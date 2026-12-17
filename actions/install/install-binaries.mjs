// 默认安装直接消费发行清单，避免为复制两个二进制求值和构建 Nix 包。
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { chmod, mkdir, mkdtemp, open, readFile, rm } from 'node:fs/promises';
import { join, resolve } from 'node:path';

// 与 Worker 安装器一致，为单个下载及其响应体保留两分钟预算。
const downloadTimeout = 120_000;
const platforms = {
  'linux-x64': 'x86_64-linux',
  'linux-arm64': 'aarch64-linux',
  'darwin-arm64': 'aarch64-darwin',
};

async function download(url) {
  assert.equal(new URL(url).protocol, 'https:', '发行产物只接受 HTTPS 地址');
  const response = await fetch(url, { signal: AbortSignal.timeout(downloadTimeout) });
  assert.ok(response.ok, '发行产物下载失败：HTTP ' + response.status);
  return response;
}

async function install() {
  const [repository, version, output] = process.argv.slice(2);
  const platform = `${process.platform}-${process.arch}`;
  const system = platforms[platform];
  assert.ok(system, '不支持的预编译工具平台：' + platform);

  // 默认只读当前 Action 的清单；显式版本才访问所选仓库的对应清单。
  let manifest;
  if (version) {
    assert.match(repository, /^[\w.-]+\/[\w.-]+$/, '工具仓库必须使用 owner/repository 格式');
    const url = `https://raw.githubusercontent.com/${repository}/${encodeURIComponent(version)}/nix/binaries.json`;
    manifest = await (await download(url)).json();
  } else {
    manifest = JSON.parse(await readFile(new URL('../../nix/binaries.json', import.meta.url), 'utf8'));
  }
  assert.ok(typeof manifest.version === 'string' && manifest.version, '发行清单缺少源码版本');
  const targets = ['nixcache-builder', 'nixcache-proxy'].map(name => {
    const target = manifest[name]?.[system];
    assert.ok(target?.url && target.hash, `发行清单缺少 ${name} 的 ${system} 产物`);
    assert.equal(new URL(target.url).protocol, 'https:', '发行产物只接受 HTTPS 地址');
    // SHA-256 的 SRI 值使用 32 字节摘要的标准 Base64 表示。
    assert.match(target.hash, /^sha256-[A-Za-z0-9+/]{43}=$/, `${name} 的 SHA-256 格式无效`);
    return { ...target, name };
  });

  const root = resolve(output);
  await mkdir(root, { recursive: true });
  const directory = await mkdtemp(join(root, 'binary-'));
  const bin = join(directory, 'bin');
  try {
    await mkdir(bin);
    console.error(`>>> Downloading verified tools for ${system} (${manifest.version})`);
    for (const target of targets) {
      const response = await download(target.url);
      const hash = createHash('sha256');
      const file = await open(join(bin, target.name), 'wx', 0o600);
      try {
        for await (const chunk of response.body) {
          hash.update(chunk);
          await file.writeFile(chunk);
        }
      } finally {
        await file.close();
      }
      assert.equal('sha256-' + hash.digest('base64'), target.hash, `${target.name} 的 SHA-256 校验失败`);
    }
    // 两个文件全部通过校验后才授予执行权限并交给 Shell 启用。
    for (const target of targets) await chmod(join(bin, target.name), 0o755);
    process.stdout.write(bin + '\n');
  } catch (error) {
    await rm(directory, { recursive: true, force: true });
    throw error;
  }
}

try {
  await install();
} catch (error) {
  console.error('::error::' + error.message);
  process.exitCode = 1;
}
