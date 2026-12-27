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
    // 对照正式响应，独立汇总 D1 返回的批处理和单条语句计量，不记录查询或参数。
    let queries = 0, read = 0, written = 0, peak = 0;
    function count({meta}) {
      queries++;
      read += meta.rows_read;
      written += meta.rows_written;
      peak = Math.max(peak, meta.rows_written);
    }
    const raw = new WeakMap();
    function observe(statement) {
      const measured = new Proxy(statement, {
        get(target, name) {
          if (name === 'bind') return (...args) => observe(target.bind(...args));
          // 旧版 Worker 使用 first()，其返回值没有 meta。基准在同一条 SQL
          // 上通过 all() 读取首行和实际计量，保留空结果或按列取值的语义。
          if (name === 'first' && request.headers.get('x-test-usage') === 'benchmark') return async column => {
            const result = await target.all();
            count(result);
            const row = result.results[0];
            if (!row) return null;
            if (column == null) return row;
            if (!(column in row)) throw new Error('D1 首行缺少指定列');
            return row[column];
          };
          if (name === 'all' || name === 'run') return async () => {
            const result = await target[name]();
            count(result);
            return result;
          };
          return typeof target[name] === 'function' && name !== 'constructor'
            ? target[name].bind(target) : target[name];
        },
      });
      raw.set(measured, statement);
      return measured;
    }
    const DB = new Proxy(env.DB, {
      get(db, name) {
        if (name === 'prepare') return sql => observe(db.prepare(sql));
        if (name !== 'batch') return typeof db[name] === 'function' && name !== 'constructor'
          ? db[name].bind(db) : db[name];
        return async statements => {
          const results = await db.batch(statements.map(s => raw.get(s) ?? s));
          results.forEach(count);
          return results;
        };
      },
    });
    const result = await new Metadata(ctx, {...env, DB}).fetch(request);
    const response = new Response(result.body, result);
    response.headers.set('x-test-usage', JSON.stringify({queries, read, written, peak}));
    return response;
  },
};
