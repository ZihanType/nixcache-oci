// 只有 cf dev 的 test 模式加载此入口。生产 Wasm 始终向 GitHub 的固定地址取公钥。
import Metadata from '../crates/nixcache-worker/build/worker/shim.mjs';

export default {
  fetch(request, env, ctx) {
    globalThis.fetch = async url => {
      if (url !== 'https://token.actions.githubusercontent.com/.well-known/jwks') {
        throw new Error('本地 Worker 不允许发起其他请求');
      }
      return new Response(env.TEST_JWKS, { headers: { 'Content-Type': 'application/json' } });
    };
    return new Metadata(ctx, env).fetch(request);
  },
};
