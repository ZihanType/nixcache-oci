// 仅共用管理机的受限环境、身份核对和只读 API。部署、迁移与清理留在独立入口。
import assert from 'node:assert/strict';

export function cfEnvironment(root) {
  return { TMPDIR:root, HOME:process.env.HOME, XDG_CONFIG_HOME:process.env.XDG_CONFIG_HOME,
    PATH:process.env.PATH, CI:'true', CF_SEND_TELEMETRY:'false' };
}

export function accountFor(auth) {
  assert.ok(auth.authenticated && auth.tokenValid && auth.accounts.length === 1);
  const account = auth.accounts[0].id;
  assert.match(account,/^[a-f0-9]{32}$/);
  return account;
}

export function versionFor(current, deployed) {
  assert.equal(current.length,1);
  assert.equal(deployed.length,1);
  assert.ok(current[0].id && current[0].id === deployed[0].id);
  return current[0].id;
}

export async function readApi(path, query) {
  // 与 actions/worker/remote.mjs 相同的 cf 1.2.0 适配和单次 30 秒超时。
  // 只对 GraphQL 只读查询发送 POST。超时须重新采集同一固定窗口，不导出凭据。
  const { n:request } = await import('../crates/nixcache-worker/node_modules/cf/dist/raw-fetch-1dbac3fb.mjs');
  if (query) {
    assert.equal(path,'/graphql');
    assert.match(query.query,/^query /);
  }
  const options = query ? {method:'POST', body:query} : {method:'GET'};
  const response = await request(path,{...options,timeoutMs:30_000});
  return response.json();
}
