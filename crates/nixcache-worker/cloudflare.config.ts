import { bindings, defineConfig } from 'cf/config';

export default defineConfig(({ mode }) => {
  const testing = mode === 'test';
  return {
    worker: {
      name: 'nixcache-metadata',
      workersDev: true,
      previewUrls: false,
      compatibilityDate: '2026-12-01',
      entrypoint: testing ? '../../test/metadata-jwks.mjs' : './build/worker/shim.mjs',
      // 记录每次调用，抽取十分之一的链路定位慢请求，控制账户共享的观测用量。
      observability: testing ? undefined : {
        enabled: true,
        redactQueryString: true,
        logs: { enabled: true, headSamplingRate: 1, invocationLogs: true, persist: true },
        traces: { enabled: true, headSamplingRate: 0.1, persist: true },
      },
      env: {
        DB: bindings.d1({ id: process.env.NIXCACHE_D1_ID, name: 'nixcache-metadata' }),
        NIXCACHE_PUBLIC_KEY: bindings.text(process.env.NIXCACHE_PUBLIC_KEY ?? ''),
        NIXCACHE_REPO: bindings.text(process.env.NIXCACHE_REPO ?? ''),
        NIXCACHE_WORKFLOW_REF: bindings.text(process.env.NIXCACHE_WORKFLOW_REF ?? ''),
        NIXCACHE_REPAIR_WORKFLOW_REF: bindings.text(process.env.NIXCACHE_REPAIR_WORKFLOW_REF ?? ''),
        NIXCACHE_GC_WORKFLOW_REF: bindings.text(process.env.NIXCACHE_GC_WORKFLOW_REF ?? ''),
        NIXCACHE_BACKUP_WORKFLOW_REFS: bindings.text(process.env.NIXCACHE_BACKUP_WORKFLOW_REFS ?? '[]'),
        NIXCACHE_REPORT_WORKFLOW_REF: bindings.text(process.env.NIXCACHE_REPORT_WORKFLOW_REF ?? ''),
        NIXCACHE_SOURCE_REFS: bindings.text(process.env.NIXCACHE_SOURCE_REFS ?? '[]'),
        ...(testing ? { TEST_JWKS: bindings.text(process.env.NIXCACHE_TEST_JWKS!) } : {}),
      },
    },
  };
});
