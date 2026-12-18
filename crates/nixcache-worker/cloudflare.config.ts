import { bindings, defineConfig } from 'cf/config';

export default defineConfig(({ mode }) => {
  // 冒烟测试自行构造有效和无效的绑定，不加载开发者的仓库名和令牌。
  const smoke = mode === 'smoke';
  return {
    worker: {
      name: 'nixcache-worker',
      compatibilityDate: '2026-12-01',
      entrypoint: smoke ? '../../test/worker-smoke.mjs' : './build/worker/shim.mjs',
      env: smoke ? {} : {
        NIXCACHE_REPO: bindings.secret(),
        GITHUB_TOKEN: bindings.secret(),
        NIXCACHE_UPSTREAM_CACHES: bindings.text('https://cache.nixos.org'),
        NIXCACHE_INDEX_TTL: bindings.text('30'),
        NIXCACHE_BASELINE_TAG: bindings.text('cache-index'),
        NIXCACHE_NAR_DELIVERY: bindings.text('proxy'),
      },
    },
  };
});
