// 仅由本机 Wrangler 加载。通过打包后的入口检查配置，不访问真实缓存。
import worker from '../crates/nixcache-worker/build/worker/shim.mjs';

export default {
  async fetch(request, _env, ctx) {
    const repo = { NIXCACHE_REPO: 'Team/nix-cache' };
    for (const [config, expected] of [
      [{ NIXCACHE_REGISTRY: 'ghcr.io' }, 'NIXCACHE_REGISTRY'],
      [{ NIXCACHE_REGISTRY: '' }, 'NIXCACHE_REGISTRY'],
      [{ NIXCACHE_REGISTRY_KIND: 'ghcr' }, 'NIXCACHE_REGISTRY_KIND'],
      [{ NIXCACHE_REPO: 'team/repo/nix-cache' }, 'owner/repo'],
    ]) {
      const response = await worker.fetch(request.clone(), { ...repo, ...config }, ctx);
      if (response.status !== 500 || !(await response.text()).includes(expected)) {
        throw new Error(`Worker 未正确拒绝配置 ${JSON.stringify(config)}`);
      }
    }
    return worker.fetch(request, repo, ctx);
  },
};
