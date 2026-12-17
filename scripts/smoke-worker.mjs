import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

// wasm-opt 会重建部分自定义段，必须检查 wasm-bindgen 读取的原始文件。
const metadata = execFileSync('cargo', ['metadata', '--locked', '--no-deps', '--format-version=1'], { encoding: 'utf8' });
const wasm = join(JSON.parse(metadata).target_directory, 'wasm32-unknown-unknown', 'release', 'nixcache_worker.wasm');
const module = new WebAssembly.Module(readFileSync(wasm));
for (const section of ['target_features', 'name']) {
  if (!WebAssembly.Module.customSections(module, section).length) {
    throw new Error(`Worker 缺少 ${section} 段，请检查 nixcache-worker 的 release 符号剥离设置`);
  }
}

// 仅检查 Runner 本地核心入口，不访问线上 Worker 或注册表。
for (let attempt = 0; attempt < 40; attempt++) {
  try {
    const response = await fetch('http://127.0.0.1:8787/nix-cache-info', { signal: AbortSignal.timeout(1000) });
    if (response.ok && (await response.text()).includes('StoreDir: /nix/store')) {
      console.log('Worker 核心已在本地运行时完成真实请求。');
      process.exit(0);
    }
  } catch {}
  await new Promise(resolve => setTimeout(resolve, 1000));
}
throw new Error('Worker 核心未能在本地运行时就绪');
