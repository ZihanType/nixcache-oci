import { cloudflare } from '@cloudflare/vite-plugin';
import { defineConfig } from 'vite';

export default defineConfig({
  plugins: [cloudflare({
    remoteBindings: false,
    // 并行回环样本会同时选中同一个调试端口，只在自动化的临时 D1 上关闭调试。
    inspectorPort: process.env.NIXCACHE_TEST_STATE ? false : undefined,
    persistState: process.env.NIXCACHE_TEST_STATE ? { path: process.env.NIXCACHE_TEST_STATE } : true,
  })],
  // Vite 把 worker-build 的 import source 转为 ?source。交给 Cloudflare 插件
  // 加载为 WebAssembly.Module，避免在 workerd 内通过 Node 文件系统读取 Wasm。
  resolve: { alias: [{ find: /\.wasm\?source$/, replacement: '.wasm?module' }] },
  // 仅在回环地址提供开发服务，端口占用时直接失败。
  server: { host: '127.0.0.1', port: 8787, strictPort: true },
});
