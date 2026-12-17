// worker-build 导出 WorkerEntrypoint 类，每组测试配置使用独立实例。
import CacheWorker from '../crates/nixcache-worker/build/worker/shim.mjs';

export default {
  async fetch(request, _env, ctx) {
    const repo = { NIXCACHE_REPO: 'Team/nix-cache' };
    for (const [config, expected] of [
      [{ NIXCACHE_REGISTRY: 'ghcr.io' }, 'NIXCACHE_REGISTRY'],
      [{ NIXCACHE_REGISTRY: '' }, 'NIXCACHE_REGISTRY'],
      [{ NIXCACHE_REGISTRY_KIND: 'ghcr' }, 'NIXCACHE_REGISTRY_KIND'],
      [{ NIXCACHE_REPO: 'team/repo/nix-cache' }, 'owner/repo'],
    ]) {
      const worker = new CacheWorker(ctx, { ...repo, ...config });
      const response = await worker.fetch(request.clone());
      if (response.status !== 500 || !(await response.text()).includes(expected)) {
        throw new Error(`Worker 未正确拒绝配置 ${JSON.stringify(config)}`);
      }
    }
    return new CacheWorker(ctx, repo).fetch(request);
  },
};
