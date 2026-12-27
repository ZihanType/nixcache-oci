// 只有 cf dev 的 test 模式加载此入口。生产 Wasm 始终向 GitHub 的固定地址取公钥。
import Metadata from '../crates/nixcache-worker/build/worker/shim.mjs';

const SystemDate = Date;

export default {
  async fetch(request, env, ctx) {
    // 时间由回环测试入口控制，生产入口不接受客户端提供的未来时间。
    const clock = request.headers.get('x-test-time');
    globalThis.Date = clock ? class extends SystemDate {
      constructor(...args) { super(...(args.length ? args : [Number(clock) * 1000])); }
    } : SystemDate;
    globalThis.fetch = async url => {
      if (url !== 'https://token.actions.githubusercontent.com/.well-known/jwks') {
        throw new Error('本地 Worker 不允许发起其他请求');
      }
      return new Response(env.TEST_JWKS, { headers: { 'Content-Type': 'application/json' } });
    };
    // 只在隔离测试服务中模拟 Worker 配置的独立更新。生产入口不安装此适配器。
    const marker = request.headers.get('x-test-maintenance');
    if (marker) env = { ...env, NIXCACHE_MAINTENANCE: marker };
    if (!request.headers.has('x-test-usage')) return new Metadata(ctx, env).fetch(request);
    // 只汇总本次本地 D1 批处理返回的计量，绝不记录查询、参数或路径。
    let read = 0, written = 0, peak = 0;
    const DB = new Proxy(env.DB, {
      get(db, name) {
        if (name !== 'batch') return typeof db[name] === 'function' && name !== 'constructor'
          ? db[name].bind(db) : db[name];
        return async statements => {
          const results = await db.batch(statements);
          for (const {meta} of results) {
            read += meta.rows_read;
            written += meta.rows_written;
            peak = Math.max(peak, meta.rows_written);
          }
          return results;
        };
      },
    });
    const result = await new Metadata(ctx, {...env, DB}).fetch(request);
    const response = new Response(result.body, result);
    response.headers.set('x-test-usage', JSON.stringify({read, written, peak}));
    return response;
  },
};
