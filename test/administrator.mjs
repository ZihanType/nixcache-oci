// cf d1 query 尚无 --local 实现。回环 API 使用真实 cf 和临时 D1，Worker 没有管理路由。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { glob } from 'node:fs/promises';
import { dirname } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { promisify } from 'node:util';
import { endpoint } from './metadata-fixture.mjs';

export async function administrator(t, { state, database, cwd, cf, env }) {
  const files = await Array.fromAsync(glob('**/*.sqlite', { cwd: state, withFileTypes: true }));
  const storage = files.find(file => file.name !== 'metadata.sqlite' && file.parentPath.includes('/d1/'));
  assert.ok(storage);
  const db = new DatabaseSync(storage.parentPath + '/' + storage.name);
  t.after(() => db.close());
  const account = '0'.repeat(32);
  const requests = [];
  const api = await endpoint(t, async (req, res) => {
    assert.equal(req.url, '/accounts/' + account + '/d1/database/' + database + '/query');
    assert.equal(req.headers.authorization, 'Bearer local-api-test');
    let body = '';
    for await (const chunk of req) body += chunk;
    requests.push(body);
    const { sql, params = [] } = JSON.parse(body);
    res.setHeader('Content-Type', 'application/json');
    try {
      const results = db.prepare(sql).all(...params);
      res.end(JSON.stringify({ success: true, errors: [], messages: [], result: [{ success: true, results }] }));
    } catch {
      res.writeHead(400).end(JSON.stringify({ success: false, errors: [{ code: 1, message: 'query failed' }] }));
    }
  });
  const run = (...args) => promisify(execFile)(process.env.NIXCACHE_BIN, args, {
    cwd, env: { ...env, PATH: dirname(cf) + ':' + env.PATH, CLOUDFLARE_ACCOUNT_ID: account,
      CLOUDFLARE_API_BASE_URL: api, CLOUDFLARE_API_TOKEN: 'local-api-test' },
  });
  const device = (...args) => run('device', ...args);
  const mode = async (...args) => (await run('reuse-mode', ...args)).stdout.trim();
  return { device, mode, requests, db };
}
