import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import test from 'node:test';
import * as proof from '../scripts/registry-proof.mjs';

const command = 'scripts/registry-proof.mjs';

test('隔离试验没有本机上传模式，也不允许指定生产包或其他仓库', () => {
  const job = {
    GITHUB_ACTIONS: 'true', GITHUB_EVENT_NAME: 'workflow_dispatch', GITHUB_REF: 'refs/heads/main',
    GITHUB_REPOSITORY: 'ZihanType/nixcache-oci', GITHUB_REPOSITORY_OWNER_ID: '321',
    GITHUB_RUN_ID: '123', GITHUB_RUN_ATTEMPT: '1', GITHUB_ACTOR: 'actor',
    GITHUB_TOKEN: 'fake-job-token', OWNER_TYPE: 'User', GITHUB_OUTPUT: '/dev/null',
  };
  for (const [env, args] of [
    [{}, []],
    [{ ...job, GITHUB_REPOSITORY: 'another/project' }, []],
    [{ ...job, GITHUB_RUN_ID: '../nix-cache' }, []],
    [{ ...job, GITHUB_REF: 'refs/heads/other' }, []],
    [job, ['zihantype/nixcache-oci/nix-cache']],
  ]) {
    const result = spawnSync(process.execPath, ['--permission', command, ...args], { env, encoding: 'utf8' });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /拒绝执行隔离试验/);
    assert.doesNotMatch(result.stderr, /fake-job-token/);
  }
});

async function exercise(t, handler) {
  const server = createServer(handler);
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  t.after(() => server.close());
  return proof.runLoopback(server.address().port);
}

test('预检发现同名包时停止，不写入也不清理', async t => {
  const requests = [];
  const report = await exercise(t, (req, res) => {
    requests.push(req.method + ' ' + req.url);
    res.end('{}');
  });
  assert.equal(report.setup, '目标已存在');
  assert.equal(requests.length, 1);
  assert.match(requests[0], /^GET \/users\/fixture\/packages\/container\/nixcache-proof-123-1-[a-f0-9-]+$/);
});

const sha = bytes => 'sha256:' + createHash('sha256').update(bytes).digest('hex');
const packagePath = '/users/fixture/packages/container/';

async function registry(t, fault) {
  const blobs = new Map(), versions = new Map(), reads = [], deletes = [], uploads = [], writes = [];
  let name, disposableId, nextId = 890, removed = false, pending = false;
  const report = await exercise(t, async (req, res) => {
    const url = new URL(req.url, 'http://localhost');
    const path = url.pathname, method = req.method;
    const reply = (status, data, headers) => {
      res.writeHead(status, headers);
      res.end(Buffer.isBuffer(data) ? data : JSON.stringify(data));
    };
    const parts = [];
    for await (const part of req) parts.push(part);
    const body = Buffer.concat(parts);
    if (method === 'DELETE') deletes.push(path);
    name ??= path.slice(packagePath.length);
    const api = packagePath + name, repo = 'fixture/' + name, base = '/v2/' + repo;
    if (path === api || path.startsWith(api + '/versions')) {
      assert.equal(req.headers.authorization, 'Bearer fake-job-token');
      if (!versions.size) return reply(404);
      if (path === api) {
        if (fault === 'delayed' && pending) {
          pending = false;
          if (!removed) return reply(404);
          return reply(200, { id: 73, name, package_type: 'container', version_count: versions.size + 1,
            owner: { login: 'Fixture', type: 'User', id: 321 } });
        }
        if (method === 'DELETE') {
          if (fault === 'denied') return reply(403, { message: 'sensitive' });
          versions.clear();
          return reply(204);
        }
        const id = fault === 'replaced' && removed ? 74 : 73;
        return reply(200, { id, name, visibility: fault === 'public' ? 'public' : 'private', package_type: 'container',
          owner: { login: 'Fixture', type: 'User', id: 321 }, version_count: versions.size });
      }
      const rows = Array.from(versions, ([tag, item]) => ({
        id: item.id, name: sha(item.bytes), metadata: { container: { tags: [tag] } },
      })).reverse();
      if (path === api + '/versions') {
        if (fault === 'unknown' && rows.length >= 3) rows[0].metadata.container.tags = ['foreign'];
        return reply(200, rows);
      }
      const row = rows.find(r => path === api + '/versions/' + r.id);
      if (!row) return reply(404);
      if (method === 'DELETE') {
        versions.delete(row.metadata.container.tags[0]);
        removed = true;
        pending = true;
        return reply(204);
      }
      return reply(200, fault === 'swapped' ? rows[0] : row);
    }
    if (path === '/token') {
      assert.equal(url.searchParams.get('scope'), `repository:${repo}:pull,push`);
      assert.equal(req.headers.authorization, 'Basic ' + Buffer.from('actor:fake-job-token').toString('base64'));
      return reply(200, { token: 'fixture-token' });
    }
    if (path === '/download') {
      assert.equal(req.headers.authorization, undefined);
      assert.equal(method, 'GET');
      return reply(200, blobs.get(url.searchParams.get('digest')));
    }
    assert.equal(req.headers.authorization, 'Bearer fixture-token');
    const opaque = fault === 'opaque' && path === '/upload';
    assert.ok(opaque || path.startsWith(base + '/'));
    const part = path.slice(base.length);
    if (part === '/blobs/uploads/' && method === 'POST') {
      if (fault === 'opaque') {
        const location = (uploads.length ? 'http://' + req.headers.host : '') + '/upload?state=a%20b~';
        return reply(202, null, { location });
      }
      if (fault === 'foreign') return reply(202, null, { location: '//127.0.0.1:1/upload?state=private' });
      if (fault === 'write-redirect') return reply(202, null, { location: '/v2/fixture/project/nix-cache/blobs/uploads/other' });
      return reply(202, null, { location: base + '/blobs/uploads/session?state=abc' });
    }
    if ((opaque || part === '/blobs/uploads/session') && method === 'PUT') {
      assert.equal(url.searchParams.get('digest'), sha(body));
      if (opaque) assert.match(req.url, /^\/upload\?state=a%20b~&digest=sha256:/);
      else assert.equal(url.searchParams.get('state'), 'abc');
      blobs.set(sha(body), body);
      uploads.push(sha(body));
      return reply(201, null, { 'docker-content-digest': sha(body) });
    }
    const ref = part.split('/').at(-1);
    if (part.startsWith('/manifests/') && method === 'PUT') {
      writes.push(ref);
      if (fault === 'limits' && ref === 'sample-16') return reply(413, { message: 'private body' });
      if (fault === 'limits' && ref === 'sample-64') return res.destroy();
      const manifest = JSON.parse(body);
      assert.equal(manifest.layers.length, 1);
      for (const d of [manifest.config, ...manifest.layers]) assert.equal(blobs.get(d.digest).length, d.size);
      const id = ++nextId;
      assert.equal(manifest.annotations['org.nixos.nixcache.managed'], 'path-proof');
      if (ref === 'path-disposable') {
        disposableId = id;
        pending = true;
      }
      versions.set(ref, { bytes: body, id });
      if (fault === 'lost-put') return res.destroy();
      return reply(201, null, { 'docker-content-digest': sha(body) });
    }
    assert.equal(method, 'GET');
    const item = versions.get(ref) ?? [...versions.values()].find(v => sha(v.bytes) === ref);
    const bytes = part.startsWith('/blobs/') ? blobs.get(ref) : item?.bytes;
    if (!bytes) return reply(404);
    if (part.startsWith('/blobs/')) {
      if (fault === 'download') return reply(removed ? 302 : 307, null, { location: '/download?digest=' + ref });
      if (fault === 'bad-download') return reply(307, null, { location: 'http://localhost:1/download?sig=private' });
      if (fault === 'corrupt' && removed) return reply(200, Buffer.alloc(bytes.length));
    }
    if (fault === 'limits' && ref === 'sample-256') return reply(200, Buffer.alloc(3 * 1024 * 1024));
    if (fault === 'limits' && ref === sha(bytes) && bytes.length > 1024 * 1024) {
      return reply(200, Buffer.from(bytes.toString().replace('\\n","org.nixos.nixcache.binding', '","org.nixos.nixcache.binding')));
    }
    reads.push({ ref, bytes, removed });
    return reply(200, bytes, { 'docker-content-digest': sha(bytes) });
  });
  return { report, reads, deletes, disposableId, uploads, writes, api: packagePath + name };
}

test('四档多行注解保留末尾换行，分别按标签和本地摘要回读原字节', async t => {
  const { report, reads } = await registry(t);
  assert.equal(report.setup, '通过');
  const samples = new Map();
  for (const { ref, bytes } of reads) {
    if (ref.startsWith('sha256:')) continue;
    const text = JSON.parse(bytes).annotations['org.nixos.nixcache.narinfo'];
    if (!text || Buffer.byteLength(text) < 16384) continue;
    assert.match(text, /^StorePath: \/nix\/store\/[^\n]+\n[\s\S]+\n$/);
    assert.ok(reads.some(entry => entry.ref === sha(bytes) && bytes.equals(entry.bytes)));
    samples.set(Buffer.byteLength(text), ref);
  }
  assert.deepEqual([...samples.keys()].sort((a, b) => a - b), [16384, 65536, 262144, 1048576]);
  for (const key of ['k16', 'k64', 'k256', 'k1024']) assert.equal(report[key], '通过');
});

test('三份清单共用正文，按编号删除其中一份后仍能读取两条路径和正文，最后清理本轮包', async t => {
  const { report, reads, disposableId, uploads, deletes, api } = await registry(t);
  assert.equal(report.shared, '通过');
  assert.equal(report.cleanup, '通过');
  assert.ok(disposableId > 0);
  assert.deepEqual(deletes, [api + '/versions/' + disposableId, api]);
  const paths = new Set();
  const shared = reads.filter(({ ref }) => !ref.startsWith('sha256:') && !ref.startsWith('sample-'));
  const disposable = shared.find(({ ref }) => ref === 'path-disposable');
  const [archive] = JSON.parse(disposable.bytes).layers;
  assert.deepEqual(uploads.sort(), [sha(Buffer.from('{}')), archive.digest].sort());
  for (const { ref, bytes, removed } of shared) {
    const manifest = JSON.parse(bytes);
    assert.deepEqual(manifest.layers, [archive]);
    if (!removed) continue;
    const text = manifest.annotations['org.nixos.nixcache.narinfo'];
    paths.add(text.split('\n')[0]);
    assert.ok(shared.some(r => !r.removed && r.ref === ref && r.bytes.equals(bytes)));
    assert.ok(reads.some(r => r.removed && r.ref === sha(bytes) && r.bytes.equals(bytes)));
  }
  assert.equal(paths.size, 2);
  assert.ok(reads.some(r => r.removed && sha(r.bytes) === archive.digest));
});

test('发现外来标签、包身份改变或版本编号与摘要不对应时停止写入和删除', async t => {
  for (const fault of ['unknown', 'replaced', 'swapped']) {
    const { report, writes, deletes, api, disposableId } = await registry(t, fault);
    assert.notEqual(report.shared, '通过');
    assert.notEqual(report.cleanup, '通过');
    assert.deepEqual(deletes, fault === 'replaced' ? [api + '/versions/' + disposableId] : []);
    assert.ok(!writes.some(tag => tag.startsWith('sample-')));
  }
});

test('合成试验包为公开时仍清理已核实的本轮包', async t => {
  const { report, deletes, api } = await registry(t, 'public');
  assert.equal(report.cleanup, '通过');
  assert.equal(deletes.at(-1), api);
});

test('逐档区分服务拒绝、传输故障、客户端限制、摘要回读丢失尾换行，保留失败后清理', async t => {
  const { report } = await registry(t, 'limits');
  assert.equal(report.k16, '服务拒绝 HTTP 413');
  assert.equal(report.k64, '传输故障');
  assert.equal(report.k256, '客户端限制');
  assert.equal(report.k1024, '清单字节不一致');
  assert.equal(report.cleanup, '通过');
  assert.doesNotMatch(JSON.stringify(report), /private body|fixture-token|fake-job-token|sha256:|store\//);
});

test('正文下载允许无凭据的 CDN 跳转，拒绝未知地址和删除后同长损坏的正文', async t => {
  const success = await registry(t, 'download');
  assert.equal(success.report.shared, '通过');
  for (const fault of ['bad-download', 'corrupt']) {
    const { report } = await registry(t, fault);
    assert.equal(report.shared, fault === 'bad-download' ? '拒绝正文跳转' : '共享正文不一致');
    assert.equal(report.cleanup, '通过');
  }
});

test('拒绝跨包上传地址，绝不沿服务端地址操作生产包', async t => {
  for (const fault of ['write-redirect', 'foreign']) {
    const { report, uploads, deletes } = await registry(t, fault);
    assert.equal(report.setup, '上传地址不属于隔离包');
    assert.deepEqual(uploads, []);
    assert.deepEqual(deletes, []);
  }
});

test('同源上传会话可以不含包路径，保留根相对和绝对地址的原始查询串', async t => {
  const { report, uploads } = await registry(t, 'opaque');
  assert.equal(report.setup, '通过');
  assert.equal(report.cleanup, '通过');
  assert.equal(uploads.length, 2);
});

test('等待包版本可见后再删除，最终清理被拒绝时不能报成功或改试另一个包', async t => {
  const delayed = await registry(t, 'delayed');
  assert.equal(delayed.report.setup, '通过');
  assert.equal(delayed.report.shared, '通过');
  assert.equal(delayed.report.cleanup, '通过');
  const denied = await registry(t, 'denied');
  assert.equal(denied.report.cleanup, '服务拒绝 HTTP 403');
  assert.deepEqual(denied.deletes, [denied.api + '/versions/' + denied.disposableId, denied.api]);
});

test('专用工作流只公开本轮各项结论，清理失败单独可见', () => {
  const workflow = readFileSync('.github/workflows/registry-proof.yml', 'utf8');
  assert.match(workflow, /github\.repository == 'ZihanType\/nixcache-oci'/);
  assert.match(workflow, /persist-credentials: false/);
  assert.doesNotMatch(workflow, /secrets\.|actions\/cache|upload-artifact|pull_request/);
  for (const key of ['setup', 'shared', 'k16', 'k64', 'k256', 'k1024', 'cleanup']) {
    const step = workflow.split('      - name: ').find(step => step.includes('steps.proof.outputs.' + key));
    assert.match(step, /if: always\(\)/);
    assert.match(step, /test "\$RESULT" = 通过/);
  }
});

test('首次清单写入后响应丢失，凭本轮摘要识别并清理，不继续试验', async t => {
  const { report, deletes, api } = await registry(t, 'lost-put');
  assert.equal(report.setup, '传输故障');
  assert.equal(report.cleanup, '通过');
  assert.deepEqual(deletes, [api]);
});
