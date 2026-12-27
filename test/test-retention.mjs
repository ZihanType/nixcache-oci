// 真实 GHCR 生命周期回归；只允许操作本次运行的隔离合成包，绝不使用生产内容。
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, mkdtempSync, readdirSync, readFileSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { zstdCompressSync, zstdDecompressSync } from 'node:zlib';
import { port, url as proxyUrl } from './proxy-port.mjs';

const env = process.env;
const local = env.NIXCACHE_TEST_GHCR_PORT;
if (local) assert.match(local, /^[1-9][0-9]{0,4}$/);
else assert.equal(env.GITHUB_ACTIONS, 'true');
const origin = local ? 'http://127.0.0.1:' + local : 'https://ghcr.io';
function codec(mode, input) {
  return execFileSync(env.NIXCACHE_LEDGER_CODEC, [mode], { input });
}
assert.match(env.GITHUB_RUN_ID ?? '', /^\d+$/);
assert.match(env.GITHUB_RUN_ATTEMPT ?? '', /^\d+$/);
assert.ok(env.GITHUB_TOKEN);
const owner = env.GITHUB_REPOSITORY_OWNER.toLowerCase();
const name = `nixcache-oci-retention-test-${env.GITHUB_RUN_ID}-${env.GITHUB_RUN_ATTEMPT}`;
const repo = `${owner}/${name}`;
const full = `${repo}/nix-cache`;
const api = (local ? origin : "https://api.github.com") + `/users/${owner}/packages/container/${encodeURIComponent(`${name}/nix-cache`)}`;
const temp = mkdtempSync(join(tmpdir(), 'nixcache-retention-'));
const bin = env.NIXCACHE_BIN;
assert.ok(bin && env.NIXCACHE_LEDGER_CODEC);
// 每轮使用独立密钥。隔离 Nix 的 narinfo 缓存，避免复用同一回环地址上一次的签名。
const childEnv = { ...env, XDG_CACHE_HOME: join(temp, 'cache'), NIX_CACHE_HOME: join(temp, 'cache'), NIXCACHE_REPO: repo, RUST_LOG: 'off', NIXCACHE_INPUT_ID: name, NIXCACHE_UPLOAD_JOURNAL: join(temp, 'uploads.jsonl'), NIXCACHE_METADATA_CACHE_DIR: join(temp, 'metadata-cache') };
let token, tokenTime = 0, proxy;
const hash = bytes => `sha256:${createHash('sha256').update(bytes).digest('hex')}`;
const storeHash = path => path.split('/').at(-1).slice(0, 32);
const narTag = digest => `nixcache-nar-${digest.slice(7)}`;

function command(file, args, extra = {}) {
  return execFileSync(file, args, { env: childEnv, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024, stdio: ['ignore', 'pipe', 'inherit'], ...extra }).trim();
}
function builder(args, targetRepo = repo) { console.log(`builder ${args.join(' ')}`); const output = command(bin, [...args, '--repo', targetRepo]); console.log(output); return output; }
function gc(args = []) {
  const output = builder(['gc', '--retention-days', '7', ...args]);
  // GC 仍然只有 JSON 机器输出，不能混入共享索引操作的发布进度。
  const rows = output.split('\n').filter(line => line.trim()).map(line => JSON.parse(line));
  return rows;
}
async function bearer() {
  if (local) return 'fixture';
  if (!token || Date.now() - tokenTime > 180000) {
    const url = new URL('https://ghcr.io/token');
    url.searchParams.set('service', 'ghcr.io');
    url.searchParams.set('scope', `repository:${full}:pull,push`);
    const response = await fetch(url, { headers: { Authorization: `Basic ${Buffer.from(`${env.GITHUB_ACTOR}:${env.GITHUB_TOKEN}`).toString('base64')}` } });
    assert.equal(response.status, 200, 'GHCR token exchange');
    token = (await response.json()).token;
    tokenTime = Date.now();
  }
  return token;
}
async function registry(path, options = {}) {
  const url = new URL(path, `${origin}/v2/${full}/`);
  assert.equal(url.origin, origin);
  const response = await fetch(url, { ...options, redirect: 'manual', headers: { Authorization: `Bearer ${await bearer()}`, Accept: 'application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json', ...options.headers } });
  if ([301, 302, 303, 307, 308].includes(response.status)) {
    const location = new URL(response.headers.get('location'), url);
    assert.equal(location.protocol, 'https:');
    // CDN 只接收签名 URL，不转发 GHCR 认证。
    const headers = { ...options.headers };
    if (location.origin === url.origin) headers.Authorization = `Bearer ${await bearer()}`;
    // 307/308 须保留 PUT 方法和请求体；改成 GET 会把上传跳转误判为权限失败。
    const method = response.status === 303 ? 'GET' : options.method;
    return fetch(location, { ...options, method, headers, redirect: 'error' });
  }
  return response;
}
async function bytes(path) { const response = await registry(path); assert.equal(response.status, 200, path); return Buffer.from(await response.arrayBuffer()); }
async function json(path) { return JSON.parse(await bytes(path)); }
async function github(path = '', method = 'GET') {
  const response = await fetch(`${api}${path}`, { method, headers: { Authorization: `Bearer ${env.GITHUB_TOKEN}`, Accept: 'application/vnd.github+json', 'X-GitHub-Api-Version': '2022-11-28' } });
  assert.ok(response.ok, `GitHub ${method}: ${response.status}`);
  return response.status === 204 ? undefined : response.json();
}
async function versions() {
  const all = [];
  for (let page = 1; ; page++) {
    const items = await github(`/versions?per_page=100&page=${page}`);
    all.push(...items);
    if (items.length < 100) return all;
    assert.ok(page < 10);
  }
}
async function putBlob(data) {
  const digest = hash(data);
  const response = await registry('blobs/uploads/', { method: 'POST' });
  assert.equal(response.status, 202);
  const location = new URL(response.headers.get('location'), `${origin}/v2/${full}/`);
  assert.equal(location.origin, origin);
  location.searchParams.set('digest', digest);
  const uploaded = await registry(location.href, { method: 'PUT', body: data, headers: { 'Content-Type': 'application/octet-stream' } });
  assert.equal(uploaded.status, 201);
  return digest;
}
async function putManifest(tag, value) {
  const body = Buffer.from(JSON.stringify(value));
  const response = await registry(`manifests/${tag}`, { method: 'PUT', body, headers: { 'Content-Type': value.mediaType } });
  assert.equal(response.status, 201);
  return hash(body);
}
async function state() {
  const index = await json('manifests/cache-index');
  assert.equal(index.annotations['org.nixos.nixcache.managed'], 'global-index-v10');
  const descriptor = index.layers[1];
  assert.equal(descriptor.mediaType, 'application/vnd.nixcache.upload-ledger.v2+msgpack+zstd');
  const layer = await bytes(`blobs/${descriptor.digest}`);
  assert.equal(hash(layer), descriptor.digest);
  const ledger = JSON.parse(codec('decode', zstdDecompressSync(layer)));
  assert.equal(ledger.repo, repo);
  return { index, ledger };
}
async function ageLedger() {
  // 仅测试夹具回拨隔离包的账本；生产 CLI 不提供绕过时钟的参数。
  assert.equal(repo, `${owner}/nixcache-oci-retention-test-${env.GITHUB_RUN_ID}-${env.GITHUB_RUN_ATTEMPT}`);
  const { index, ledger } = await state();
  for (const descriptor of index.layers) {
    assert.equal(descriptor.size, (await bytes('blobs/' + descriptor.digest)).length);
  }
  const old = new Date(Date.now() - 8 * 86400000).toISOString();
  for (const key of Object.keys(ledger.uploads)) ledger.uploads[key] = old;
  ledger.updated = old;
  const body = zstdCompressSync(codec('encode', Buffer.from(JSON.stringify(ledger))));
  index.layers[1].digest = await putBlob(body);
  index.layers[1].size = body.length;
  await putManifest('cache-index', index);
}
function add(name, content) {
  const path = join(temp, name);
  writeFileSync(path, content);
  return command('nix-store', ['--add', path]);
}
function root(name, dependency, tool = dependency) {
  const shell = `printf '%s:%s' '${name}' "$dependency" > "$out"`;
  // 显式声明输入上下文，Nix 才会把共享路径登记为输出的引用。
  const expr = `derivation { name = ${JSON.stringify(name)}; system = builtins.currentSystem; builder = "/bin/sh"; tool = builtins.storePath ${JSON.stringify(tool)}; dependency = builtins.storePath ${JSON.stringify(dependency)}; args = [ "-c" ${JSON.stringify(shell)} ]; }`;
  return command('nix-build', ['--no-out-link', '--option', 'sandbox', 'false', '--option', 'builders', '', '--expr', expr]);
}
async function capture(label, system, paths) {
  const output = join(temp, label + '.json');
  builder(['capture', '--system', system, '--signing-key-file', join(temp, 'secret'), '--output-receipt', output, '--run-id', env.GITHUB_RUN_ID, '--job-id', label, ...paths.flatMap(path => ['--path', path])]);
  const receipt = JSON.parse(readFileSync(output));
  assert.ok(Object.keys(receipt.outcomes).length > 0);
  return {path: output, receipt};
}

// GitHub Action 的默认 repository 含大写 owner；验证规范化后仍能连续发布。
function promote(...captures) {
  const output = builder(['promote', ...captures.flatMap(item => ['--receipt', item.path])], repo.toUpperCase());
  // 关闭 tracing 时仍必须默认显示数量和阶段，不能只依赖 RUST_LOG=info。
  assert.match(output, /\[发布进度\].*校验并准备 NAR 受控清单/);
  assert.match(output, /\[发布进度\].*提交全局索引和账本.*完成/);
  assert.match(output, /\[发布进度\] 发布完成：.*总用时 [0-9.]+ 秒/);
  assert.match(output, /提交全局索引和账本.*调用 GET \d+ \/ HEAD \d+ \/ 写入 [1-9]\d* \/ DELETE \d+/);
}

try {
  command('nix-store', ['--generate-binary-cache-key', 'retention-test-1', join(temp, 'secret'), join(temp, 'public')]);
  childEnv.NIXCACHE_PUBLIC_KEY = readFileSync(join(temp, 'public'), 'utf8').trim();
  // 真实 GHCR 由发行任务先执行 init Action，回环环境由 Python 夹具先建包。
  const empty = await bytes('manifests/cache-index');
  builder(['init']);
  assert.deepEqual(await bytes('manifests/cache-index'), empty);
  const shared = add('shared', `shared-${env.GITHUB_RUN_ID}`);
  const buildOnly = add('build-only', `builder-${env.GITHUB_RUN_ID}`);
  const oldRoot = root('old-root', shared), otherRoot = root('darwin-root', shared), newRoot = root('new-root', shared, buildOnly);
  assert.ok(command('nix-store', ['--query', '--references', oldRoot]).split('\n').includes(shared));
  const linux = await capture('first-linux', 'x86_64-linux', [oldRoot, shared, buildOnly]);
  const darwin = await capture('first-darwin', 'aarch64-darwin', [otherRoot, shared]);
  // 模拟重跑时复用前一轮成功回执，必须先核对每份归档的实际保存大小。
  childEnv.GITHUB_RUN_ATTEMPT = String(Number(env.GITHUB_RUN_ATTEMPT) + 1);
  promote(linux, darwin);
  childEnv.GITHUB_RUN_ATTEMPT = env.GITHUB_RUN_ATTEMPT;
  // 临时包只含本脚本生成的样本，可见性由账户策略决定；生产私有包的权限另行验收。
  assert.ok(['public', 'private'].includes((await github()).visibility));
  const first = await state();
  assert.ok(first.index.layers.length > 2);
  assert.equal(first.index.manifests, undefined);
  const initial = await bytes('manifests/cache-index');
  builder(['gc','--check-permissions']);
  assert.deepEqual(await bytes('manifests/cache-index'), initial);
  assert.throws(() => builder(['capture', '--path', shared, '--capture-mode', 'build-closure']));
  assert.throws(() => builder(['capture', '--path', shared, '--build-json', 'missing.json']));
  assert.equal(Object.keys(first.ledger.uploads).length, 4);
  assert.equal(Object.keys(first.ledger.nars).length, 4);
  await ageLedger();
  const firstAged = await state();
  const build = join(temp, 'build.json');
  const result = { drvPath: command('nix-store', ['--query', '--deriver', newRoot]), outputs: { out: newRoot } };
  writeFileSync(build, JSON.stringify([result, result]));
  const captureBuild = (label, ...args) => {
    const path = join(temp, label + '.json');
    builder(['capture', '--system', 'x86_64-linux', '--build-json', build,
      '--signing-key-file', join(temp, 'secret'), '--output-receipt', path, ...args]);
    return { path, receipt: JSON.parse(readFileSync(path)) };
  };
  // 同一构建结果分别按默认运行时和 Action 传入的构建模式发布。
  const probe = add('runtime-probe', `runtime-${env.GITHUB_RUN_ID}`);
  const extra = buildOnly;
  writeFileSync(build, JSON.stringify([{ ...result, outputs: { dev: extra, out: newRoot } }, result]));
  const multi = captureBuild('multi');
  assert.deepEqual(multi.receipt.capture.roots, [extra, newRoot].sort());
  writeFileSync(build, JSON.stringify([{ outputs: result.outputs }]));
  assert.throws(() => captureBuild('no-derivation', '--capture-mode', 'build-closure'));
  writeFileSync(build, JSON.stringify([result, result]));
  const runtime = captureBuild('runtime', '--probe', probe);
  assert.equal(runtime.receipt.capture.build_json_mode, 'runtime-closure');
  assert.deepEqual(runtime.receipt.capture.roots, [newRoot]);
  assert.deepEqual(new Set(runtime.receipt.capture.runtime), new Set([newRoot, shared]));
  assert.deepEqual(new Set(Object.keys(runtime.receipt.outcomes)), new Set([newRoot, shared, probe].map(storeHash)));
  assert.deepEqual(new Set(runtime.receipt.active_gc_roots), new Set([newRoot, probe].map(storeHash)));
  assert.ok(!runtime.receipt.capture.paths.some(item => item.path === buildOnly));
  childEnv.NIXCACHE_EXPECT_SYSTEMS = 'x86_64-linux';
  promote(runtime);
  const afterRuntime = await state();
  assert.equal(afterRuntime.ledger.uploads[storeHash(buildOnly)], firstAged.ledger.uploads[storeHash(buildOnly)]);
  assert.notEqual(afterRuntime.ledger.uploads[storeHash(shared)], firstAged.ledger.uploads[storeHash(shared)]);

  const buildProbe = add('build-probe', `build-${env.GITHUB_RUN_ID}`);
  childEnv.NIXCACHE_CAPTURE_MODE = 'build-closure';
  const again = captureBuild('refresh-linux', '--probe', buildProbe);
  delete childEnv.NIXCACHE_CAPTURE_MODE;
  assert.equal(again.receipt.capture.build_json_mode, 'build-closure');
  assert.deepEqual(again.receipt.capture.runtime, runtime.receipt.capture.runtime);
  assert.deepEqual(again.receipt.capture.roots, [newRoot]);
  assert.ok(again.receipt.capture.paths.some(item => item.path === buildOnly));
  assert.ok(again.receipt.outcomes[storeHash(buildOnly)].kind === 'reused');
  assert.ok(again.receipt.active_gc_roots.includes(storeHash(buildOnly)));
  assert.ok(again.receipt.capture.paths.every(item => !item.path.endsWith('.drv')));
  const bad = join(temp,'bad.json');
  const incomplete = structuredClone(again.receipt);
  incomplete.capture.runtime = [newRoot];
  writeFileSync(bad, JSON.stringify(incomplete));
  assert.throws(() => builder(['promote', '--receipt', bad]));
  const tampered=structuredClone(again.receipt);
  tampered.capture.paths.find(item=>item.path===shared).narSize++;
  writeFileSync(bad,JSON.stringify(tampered));
  assert.throws(()=>builder(['promote','--receipt',bad]));
  delete tampered.capture;
  writeFileSync(bad,JSON.stringify(tampered));
  assert.throws(()=>builder(['promote','--receipt',bad]));
  assert.equal(Object.values(again.receipt.outcomes).filter(o=>o.kind==='uploaded').length, 1, '复用 NAR 不得重新上传');
  promote(again);
  delete childEnv.NIXCACHE_EXPECT_SYSTEMS;
  const roots = captureBuild('roots', '--capture-mode', 'roots-only');
  assert.deepEqual(roots.receipt.capture.paths.map(item => item.path), [newRoot]);
  assert.deepEqual(roots.receipt.capture.runtime, []);
  assert.throws(() => captureBuild('diff', '--capture-mode', 'diff-all'));
  const refreshed = await state();
  const threshold = Date.now() - 60000;
  for (const path of [newRoot, shared, buildOnly]) assert.ok(Date.parse(refreshed.ledger.uploads[storeHash(path)]) > threshold);
  for (const path of [oldRoot, otherRoot]) assert.ok(Date.parse(refreshed.ledger.uploads[storeHash(path)]) < threshold);
  // 纯刷新只更新账本，所有分片均复用。
  const beforeReuse = readFileSync(childEnv.NIXCACHE_UPLOAD_JOURNAL, 'utf8');
  const pure = await capture('refresh-only', 'x86_64-linux', [newRoot, shared, buildOnly]);
  assert.equal(Object.values(pure.receipt.outcomes).filter(o=>o.kind==='uploaded').length, 0);
  const reuseEvents = readFileSync(childEnv.NIXCACHE_UPLOAD_JOURNAL, 'utf8').slice(beforeReuse.length).trim().split('\n').map(line => JSON.parse(line));
  assert.ok(reuseEvents.some(event => event.event === 'journal'), '复用阶段仍初始化零上传计量');
  assert.equal(reuseEvents.filter(event => event.event === 'end').reduce((sum, event) => sum + event.body_bytes, 0), 0, '已有内容不能计为实际上传');
  promote(pure);
  const renewed = (await state()).index.layers;
  assert.deepEqual(renewed[0], refreshed.index.layers[0]);
  assert.notEqual(renewed[1].digest, refreshed.index.layers[1].digest);
  assert.deepEqual(renewed.slice(2), refreshed.index.layers.slice(2));
  // 同一 NAR 版本额外增加标签，不得使过期内容获得无限保留。
  const aliasedDigest = linux.receipt.outcomes[storeHash(oldRoot)]?.entry?.nar_digest;
  await putManifest('retention-test-extra-alias',await json(`manifests/${narTag(aliasedDigest)}`));
  assert.ok((await versions()).some(version=>version.metadata?.container?.tags?.includes('retention-test-extra-alias')));
  const before = await bytes('manifests/cache-index');
  const plan = gc(['--dry-run'])[0];
  assert.equal(plan.expiredEntries, 2);
  assert.equal(plan.candidateNarVersions, 2);
  assert.deepEqual(new Set(plan.expiredPaths.map(row=>row.storePath)),new Set([oldRoot,otherRoot]));
  for (const row of plan.expiredPaths) assert.equal(row.storedBytes,first.ledger.nars[row.narDigest].compressed_size);
  // 模拟 artifact 传递后从新目录启动 GC，并损坏当前账本副本，验证校验失败时回源。
  const transferred = join(temp,'metadata-transferred');
  cpSync(childEnv.NIXCACHE_METADATA_CACHE_DIR,transferred,{recursive:true});
  childEnv.NIXCACHE_METADATA_CACHE_DIR = transferred;
  const currentLedgerDigest = (await state()).index.layers[1].digest;
  function metadataFiles(directory) {
    return readdirSync(directory,{withFileTypes:true}).flatMap(entry=>entry.isDirectory() ? metadataFiles(join(directory,entry.name)) : [join(directory,entry.name)]);
  }
  const ledgerFiles = metadataFiles(transferred).filter(path=>path.endsWith('-'+currentLedgerDigest.slice(7)));
  assert.equal(ledgerFiles.length,1,'原生命令应已预热可复用的账本元数据');
  writeFileSync(ledgerFiles[0],'corrupted fixture metadata');
  const humanFile = join(temp,'gc-human.jsonl'), summaryFile = join(temp,'gc-summary.md');
  const previousSummary = childEnv.GITHUB_STEP_SUMMARY;
  childEnv.GITHUB_STEP_SUMMARY = summaryFile;
  const human = builder(['gc','--retention-days','7','--dry-run','--report-format','human','--report-file',humanFile]);
  if (previousSummary === undefined) delete childEnv.GITHUB_STEP_SUMMARY;
  else childEnv.GITHUB_STEP_SUMMARY = previousSummary;
  assert.match(human,/无引用 NAR/);
  assert.match(human,/读取全局分片.*完成.*缓存命中 [1-9]\d*，未命中 0/);
  assert.match(human,/读取上传时间账本.*完成.*无效 1/);
  assert.match(human,/扫描未登记的孤立 NAR.*完成.*调用 GET/);
  assert.match(human,/回收结束：总用时 [0-9.]+ 秒/);
  for (const path of [oldRoot,otherRoot]) assert.ok(human.includes(path));
  assert.ok(readFileSync(summaryFile,'utf8').includes('试运行，未执行删除'));
  assert.ok(readFileSync(summaryFile,'utf8').includes(oldRoot));
  const audit = readFileSync(humanFile,'utf8').trim().split('\n').map(line=>JSON.parse(line));
  assert.deepEqual(audit.find(row=>row.policy==='last-uploaded'),plan);
  assert.deepEqual(await bytes('manifests/cache-index'), before, 'dry-run 必须完全只读');
  const oldDigests = [oldRoot, otherRoot].map(path => first.ledger.nars[linux.receipt.outcomes[storeHash(path)]?.entry?.nar_digest ?? darwin.receipt.outcomes[storeHash(path)]?.entry?.nar_digest].manifest_digest);
  const oldVersions = (await versions()).filter(item => oldDigests.includes(item.name)).map(item => item.id);
  assert.equal(oldVersions.length, 2);
  const firstRows = gc(['--max-deletions', '1']);
  const firstGc = firstRows.at(-1);
  const firstDeleted = firstRows.find(row=>row.event==='narResult' && row.status==='deleted');
  assert.ok(firstDeleted.storePaths.length > 0);
  assert.equal(firstGc.deletedStoredBytes,firstDeleted.storedBytes);
  const pending = await state();
  assert.equal(Object.keys(pending.ledger.retired_paths).length,1);
  assert.equal(firstGc.deletedNarVersions, 1);
  assert.equal(firstGc.pendingNarVersions, 1);
  // 已发布数据及未完成的回收记录在重复初始化后必须保持原样。
  const pendingIndex = await bytes('manifests/cache-index');
  const journal = childEnv.NIXCACHE_UPLOAD_JOURNAL;
  childEnv.NIXCACHE_UPLOAD_JOURNAL = join(temp, 'repeat-init.jsonl');
  builder(['init']);
  assert.deepEqual(readFileSync(childEnv.NIXCACHE_UPLOAD_JOURNAL, 'utf8').trim().split('\n').map(line => JSON.parse(line).event), ['journal']);
  childEnv.NIXCACHE_UPLOAD_JOURNAL = journal;
  assert.deepEqual(await bytes('manifests/cache-index'), pendingIndex);
  const secondGc = gc(['--max-deletions', '1']);
  assert.equal(secondGc[0].expiredEntries, 0, '逻辑条目已删除后仍需处理待回收记录');
  assert.equal(secondGc.at(-1).deletedNarVersions, 1);
  assert.equal(secondGc.at(-1).pendingNarVersions, 0);
  const secondDeleted = secondGc.find(row=>row.event==='narResult' && row.status==='deleted');
  assert.ok(secondDeleted.storePaths.length > 0,'下轮 GC 仍可列出前一轮退出索引的路径');
  assert.deepEqual(new Set([...firstDeleted.storePaths,...secondDeleted.storePaths]),new Set([oldRoot,otherRoot]));
  assert.ok(!Object.keys((await state()).ledger.retired_paths ?? {}).length);
  // 两轮删除后的账本已无待处理项，再次 GC 不能刷新时间戳或重新提交。
  const stable = await bytes('manifests/cache-index');
  const unchanged = gc(['--max-deletions', '1']);
  assert.ok(unchanged.some(row => row.event === 'indexUnchanged'));
  assert.deepEqual(await bytes('manifests/cache-index'), stable);
  const remaining = await versions();
  assert.ok(remaining.every(item => !oldVersions.includes(item.id)));
  assert.equal((await registry('manifests/retention-test-extra-alias')).status,404,'额外标签应随已过期版本一起删除');
  const kept = await state();
  assert.equal(Object.keys(kept.ledger.nars).length, 5);
  for (const digest of Object.keys(kept.ledger.nars)) {
    assert.equal((await registry(`manifests/${narTag(digest)}`)).status, 200);
    assert.equal((await registry(`blobs/${digest}`, { method: 'HEAD' })).status, 200);
  }
  // 旧 GC 回归仅用回执中已签名的条目提供固定读取样例，不再要求代理读取旧版 GHCR 索引。
  childEnv.NIXCACHE_INPUT_ID_FILE = join(temp, 'input-id');
  writeFileSync(childEnv.NIXCACHE_INPUT_ID_FILE, name);
  const records = [linux, runtime, again].flatMap(({ receipt }) => Object.entries(receipt.outcomes))
    .filter(([hash, outcome]) => hash !== storeHash(oldRoot) && outcome.kind === 'uploaded')
    .sort(([a], [b]) => a < b ? -1 : 1).map(([, outcome]) => outcome.entry);
  assert.equal(records.length, 5);
  writeFileSync(env.TEST_READ_FIXTURE, JSON.stringify({ key: childEnv.NIXCACHE_PUBLIC_KEY, entries: records }));
  proxy = spawn(bin, ['proxy', '--repo', repo, '--upstream', '', '--port', port], { env: childEnv, stdio: ['ignore', 'inherit', 'inherit'] });
  let ready = false;
  for (let i = 0; i < 60; i++) {
    try { if ((await fetch(proxyUrl + '/nix-cache-info')).ok) { ready = true; break; } } catch { /* 等待进程监听 */ }
    await new Promise(resolve => setTimeout(resolve, 500));
  }
  assert.ok(ready, '本地读取代理必须就绪');
  const destination = `file://${join(temp, 'verified')}?compression=zstd`;
  const nar=runtime.receipt.outcomes[storeHash(newRoot)]?.entry?.narinfo_meta;
  const part=await fetch(proxyUrl + '/nar/'+nar.nar_basename,{headers:{Range:'bytes=1-4'}});
  assert.equal(part.status,206);
  assert.equal(part.headers.get('Content-Range'), 'bytes 1-4/'+nar.file_size);
  assert.equal((await part.arrayBuffer()).byteLength,4);
  command(bin, ['verify', '--from', proxyUrl, '--receipt', runtime.path, '--to', destination]);
  command(bin, ['verify', '--from', proxyUrl, '--receipt', again.path, '--to', `file://${join(temp, 'verified-build')}?compression=zstd`]);
  command(bin, ['verify', '--from', proxyUrl, '--receipt', runtime.path, '--probe-only', '--to', `file://${join(temp, 'verified-probe')}`]);
  const inventory=join(temp,'inventory.json');
  // 使用非默认预算，确认真实 CLI 和报告记录的是同一份 HTTP 请求额度。
  const requestBudget = 60000;
  builder(['inventory','--request-budget',String(requestBudget),'--output',inventory]);
  const totals=JSON.parse(readFileSync(inventory)).inventory;
  assert.equal(totals.complete,true);
  assert.equal(totals.requestBudget, requestBudget);
  assert.ok(totals.requests > 0 && totals.requests <= requestBudget);
  assert.equal(totals.categories[0].objects,5);
  console.log('隔离 GHCR：上传续期、纯刷新复用、跨平台共享 NAR、dry-run、批次重试和保留内容下载均通过。');
} finally {
  proxy?.kill('SIGTERM');
  // 精确删除本次测试包；绝不接受外部传入的生产仓库名。
  const response = await fetch(api, { method: 'DELETE', headers: { Authorization: `Bearer ${env.GITHUB_TOKEN}`, Accept: 'application/vnd.github+json' } });
  assert.ok([204, 404].includes(response.status), `测试包清理失败：${response.status}`);
  rmSync(temp, { recursive: true, force: true });
}
