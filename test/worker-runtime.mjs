// 用真实发行入口与内存 GHCR 回归全局索引、认证、缓存隔离、范围读取及直链。
// Node 提供原生 WebAssembly 和 Fetch API，仅替代 Cloudflare 宿主对象与外部请求。
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { registerHooks } from 'node:module';
import { zstdCompressSync } from 'node:zlib';

registerHooks({
  resolve(name, context, next) {
    if (name !== 'cloudflare:workers') return next(name, context);
    const host = `
      export class WorkerEntrypoint {
        constructor(ctx, env) { this.ctx = ctx; this.env = env; }
      }
      export const tracing = { getActiveSpan() {} };
    `;
    return { shortCircuit: true, url: 'data:text/javascript,' + encodeURIComponent(host) };
  },
});
globalThis.addEventListener = () => {};
globalThis.self = globalThis;
const { default: CacheWorker } = await import('../crates/nixcache-worker/build/worker/shim.mjs');

const repo = 'test/repo';
const hash = '0'.repeat(32);
const filename = hash + '.nar.zst';
const archive = Buffer.from('1234567890');
const cdn = 'https://pkg-containers.githubusercontent.com/fixture?sig=temporary';
const sha = (...parts) => createHash('sha256').update(Buffer.concat(parts)).digest();
const digest = bytes => 'sha256:' + bytes.toString('hex');
const byte = (...values) => Buffer.from(values);
const u16 = value => byte(value >> 8, value);
function u64(value) {
  const result = Buffer.alloc(8);
  result.writeBigUInt64BE(BigInt(value));
  return result;
}

// 只编码本测试所需的 MessagePack 子集，使用定长类型标记，保留字段名。
function pack(value) {
  if (value == null) return byte(0xc0);
  if (typeof value === 'number') return Buffer.concat([byte(0xcf), u64(value)]);
  if (typeof value === 'string') return Buffer.concat([byte(0xda), u16(Buffer.byteLength(value)), Buffer.from(value)]);
  if (Array.isArray(value)) return Buffer.concat([byte(0xdc), u16(value.length), ...value.map(pack)]);
  const fields = Object.entries(value);
  return Buffer.concat([byte(0xde), u16(fields.length), ...fields.flat().map(pack)]);
}

const string = value => Buffer.concat([u64(Buffer.byteLength(value)), Buffer.from(value)]);
const merkle = (name, ...parts) => sha(string('nixcache/merkle/v10/' + name), ...parts);

// ADR 0018 的最小 v10 清单。按 sharding.rs 的规范编码独立计算 Merkle 值，
// 使用一个非空分片和 31 个空分片，另生成一次发布前的全空快照。
function fixture(populated) {
  const alphabet = '0123456789abcdfghijklmnpqrsvwxyz';
  const generated = '2026-12-17T10:01:22Z';
  const meta = {
    store_path: '/nix/store/' + hash + '-pkg', nar_basename: filename,
    compression: null, file_hash: null, file_size: archive.length,
    nar_hash: digest(sha(archive)), references: [], deriver: null, signatures: [], ca: null,
  };
  const entry = {
    name: 'pkg', system: 'x86_64-linux', narinfo_meta: meta, nar_digest: digest(sha(archive)),
    nar_size: archive.length, added: generated, origin: null,
  };
  const leaf = merkle('entry-leaf', string(hash), string(entry.name), byte(1), string(entry.system),
    string(meta.store_path), string(filename), byte(0, 0, 1), u64(meta.file_size), string(meta.nar_hash),
    u64(0), byte(0), u64(0), byte(0), sha(archive), u64(entry.nar_size), string(generated), byte(0));
  const payload = pack({ version: 10, shard_id: 0, prefix: '0', entries: { [hash]: entry } });
  const shard = zstdCompressSync(payload);
  const empty = merkle('empty-subtree', u64(0), byte(0));
  const shards = [];
  let leaves = [];
  for (let id = 0; id < 32; id++) {
    const prefix = alphabet[id];
    const count = Number(populated && id === 0);
    const size = count * shard.length;
    const rawSize = count * payload.length;
    const root = merkle('shard-root', u16(id), string(prefix), u64(count), count ? leaf : empty);
    shards.push({
      shard_id: id, prefix, blob_digest: count ? digest(sha(shard)) : '', compressed_size: size,
      uncompressed_size: rawSize, entry_count: count, merkle_hash: digest(root),
    });
    const blob = count ? [byte(1), sha(shard)] : [byte(0)];
    leaves.push(merkle('descriptor-leaf', u16(id), string(prefix), ...blob, u64(size), u64(rawSize), u64(count), root));
  }
  for (let level = 1; leaves.length > 1; level++) {
    const next = [];
    for (let i = 0; i < leaves.length; i += 2) {
      next.push(merkle('root-node', u64(level), byte(2), leaves[i], leaves[i + 1]));
    }
    leaves = next;
  }
  const root = zstdCompressSync(pack({
    version: 10, repo, registry: 'ghcr.io', generated, public_key: 'fixture', shards,
    merkle_root: digest(merkle('root-root', u64(shards.length), leaves[0])), last_promoted_run: null,
  }));
  const layer = (name, bytes) => ({
    mediaType: 'application/vnd.nix.cache.' + name + '.v10+msgpack+zstd', digest: digest(sha(bytes)), size: bytes.length,
  });
  const image = Buffer.from(JSON.stringify({
    schemaVersion: 2, mediaType: 'application/vnd.oci.image.manifest.v1+json',
    config: { mediaType: 'application/vnd.oci.image.config.v1+json', digest: digest(sha(Buffer.from('{}'))), size: 2 },
    // 不提供账本内容，读取客户端若误下载此层，测试会失败。
    layers: [layer('root', root), {
      mediaType: 'application/vnd.nixcache.upload-ledger.v2+msgpack+zstd',
      digest: digest(sha(Buffer.from('ledger'))), size: 6,
    }, ...(populated ? [layer('shard', shard)] : [])],
    annotations: { 'org.nixos.nixcache.managed': 'global-index-v10' },
  }));
  return { image, root, shard };
}

const empty = fixture(false);
const published = fixture(true);
let current = published;
let rejectOnce = false;
let failHead = false;
let failRoot = false;
let official;
let cancelled = 0;
const calls = [];
const range = { Range: 'bytes=1-4', 'If-Range': '"etag"' };
const redirect = () => new Response(new ReadableStream({ cancel() { cancelled++; } }), {
  status: 307, headers: { Location: cdn },
});

globalThis.fetch = async request => {
  const { url, headers, method } = request;
  calls.push(request);
  const { pathname, host } = new URL(url);
  if (url === cdn) {
    if (failRoot) throw new Error('模拟 CDN 连接丢失');
    return new Response(archive.subarray(1, 5), {
      status: 206, headers: { 'Content-Length': '4', 'Content-Range': 'bytes 1-4/10' },
    });
  }
  if (host === 'cache.nixos.org') {
    assert.equal(headers.has('Authorization'), false);
    return official(request);
  }
  if (host !== 'ghcr.io') throw new Error('禁止外部请求');
  if (pathname === '/token') return Response.json({ token: 'registry-bearer' });
  if (!headers.has('Authorization') || (rejectOnce && pathname.endsWith('/' + digest(sha(archive))))) {
    rejectOnce = false;
    return new Response('unauthorized', {
      status: 401, headers: { 'WWW-Authenticate': 'Bearer realm="https://ghcr.io/token"' },
    });
  }
  if (method === 'HEAD' && failHead) return new Response(null, { status: 503 });
  const file = pathname.split('/').at(-1);
  if (file === digest(sha(archive))) return redirect();
  if (file === digest(sha(current.root)) && failRoot) return redirect();
  const bytes = file === 'cache-index' ? current.image
    : [current.root, current.shard].find(blob => digest(sha(blob)) === file);
  if (!bytes) return new Response('missing', { status: 404 });
  return new Response(method === 'HEAD' ? null : bytes, {
    headers: { 'Docker-Content-Digest': digest(sha(bytes)), 'Content-Length': String(bytes.length) },
  });
};

async function read(path, env = {}, headers = {}) {
  calls.length = 0;
  const worker = new CacheWorker({}, {
    NIXCACHE_REPO: repo, GITHUB_TOKEN: 'fixture-token', REGISTRY_USERNAME: 'tester',
    NIXCACHE_UPSTREAM_CACHES: '', ...env,
  });
  return worker.fetch(new Request('https://cache.invalid/' + path, { headers }));
}

const info = hash + '.narinfo';
const nar = 'nar/' + filename;
const success = await read(info);
assert.equal(success.status, 200);
assert.equal(success.headers.get('x-nixcache-version'), '10');
assert.ok((await success.text()).includes('URL: nar/' + filename + '\n'));
const tokenRequest = calls.find(request => new URL(request.url).pathname === '/token');
assert.equal(tokenRequest.headers.get('Authorization'), 'Basic ' + btoa('tester:fixture-token'));
assert.equal((await read(info)).status, 200);
assert.equal(calls.length, 0, '同一实例复用已校验元数据');

const partial = await read(nar, {}, range);
assert.equal(partial.status, 206);
assert.ok(!calls.some(req => new URL(req.url).pathname === '/token'), '读取 NAR 复用同一凭据的有效令牌');
assert.equal(partial.headers.get('content-range'), 'bytes 1-4/10');
assert.equal(partial.headers.get('x-nixcache-stream'), 'native');
assert.equal(await partial.text(), '2345');
const download = calls.at(-1);
assert.equal(download.url, cdn);
assert.equal(download.headers.get('Authorization'), null);
for (const [name, value] of Object.entries(range)) assert.equal(download.headers.get(name), value);
assert.equal(cancelled, 1);

const direct = await read(nar, { NIXCACHE_NAR_DELIVERY: 'redirect' }, range);
assert.equal(direct.status, 307);
assert.equal(direct.headers.get('location'), cdn);
assert.equal(await direct.text(), '');
assert.equal(calls.some(request => request.url === cdn), false);
assert.equal(cancelled, 2);

rejectOnce = true;
assert.equal((await read(nar, { NIXCACHE_NAR_DELIVERY: 'redirect' }, range)).status, 307);
assert.equal(calls.filter(req => new URL(req.url).pathname === '/token').length, 1, '401 后仅刷新一次令牌');

assert.equal((await read(info, { GITHUB_TOKEN: 'rotated' })).status, 200);
assert.equal(calls.find(req => new URL(req.url).pathname === '/token').headers.get('Authorization'), 'Basic ' + btoa('tester:rotated'));
const fallback = { NIXCACHE_UPSTREAM_CACHES: 'https://cache.nixos.org' };
const missing = 'nar/another.nar.xz';
let upstreamCount = 0;
official = request => {
  assert.equal(request.url, 'https://cache.nixos.org/' + missing);
  assert.equal(request.headers.get('If-Range'), range['If-Range']);
  if (++upstreamCount < 3) return new Response(null,{status:503});
  return new Response('2345', {status:206,headers:{'Content-Range':'bytes 1-4/10','Content-Length':'4'}});
};
assert.equal((await read(missing, fallback, {...range, Authorization:'Basic client'})).status,206);
assert.equal(upstreamCount,3);
for (const [status,headers,expected] of [
  [206,{'Content-Range':'bytes 1-4/10','Content-Length':'1'},502],
  [307,{Location:cdn},502],[416,{'Content-Range':'bytes */10'},416],[404,{},404],[403,{},502],
]) {
  official = () => new Response(null,{status,headers});
  assert.equal((await read(missing,fallback,range)).status,expected);
  assert.ok(calls.every(req => req.url !== cdn));
}

// 切换包及标签后不能沿用原实例命中的条目，且故障不能冒充 404。
assert.equal((await read(info, { NIXCACHE_REPO: 'other/repo' })).status, 502);
assert.ok(calls.some(request => request.url.includes('/other/repo/')));
assert.equal((await read(info)).status, 200);
assert.equal((await read(info, { NIXCACHE_BASELINE_TAG: 'missing' })).status, 502);
current = empty;
failHead = true;
for (const path of [info, info, nar]) {
  assert.equal((await read(path)).status, 502);
  assert.equal(calls.filter(request => request.method === 'HEAD' && request.headers.has('Authorization')).length, 3);
}
failHead = false;
current = published;
assert.equal((await read(nar, {}, range)).status, 206, '跨实例下载应在未命中时发现新发布的索引');

failRoot = true;
const status = await (await read('_status', { NIXCACHE_INDEX_TTL: '0' })).json();
assert.equal(status.remote_connected, false);
assert.equal(calls.filter(request => request.url === cdn).length, 3, '元数据 GET 在 CDN 断连后只重试两次');
assert.doesNotMatch(status.remote_error, /sig=|temporary|githubusercontent/);
console.log('真实 Wasm 已验证全局索引、目标隔离、故障回退、范围请求及受限直链。');
