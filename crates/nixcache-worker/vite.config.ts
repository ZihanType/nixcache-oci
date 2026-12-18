import { cloudflare } from '@cloudflare/vite-plugin';
import { defineConfig } from 'vite';

export default defineConfig({
  plugins: [cloudflare()],
  // Vite 把 worker-build 的 import source 转为 ?source。交给 Cloudflare 插件
  // 加载为 WebAssembly.Module，避免在 workerd 内通过 Node 文件系统读取 Wasm。
  resolve: { alias: [{ find: /\.wasm\?source$/, replacement: '.wasm?module' }] },
  // 与 scripts/smoke-worker.mjs 使用同一回环地址，端口占用时直接失败。
  server: { host: '127.0.0.1', port: 8787, strictPort: true },
});
