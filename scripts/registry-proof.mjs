import { createHash, randomUUID } from 'node:crypto';
import { appendFileSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';

// 只有专用的 Actions 任务可以执行线上验证，调用方不能传入包名或服务地址。
const repository = 'ZihanType/nixcache-oci';

function authorized(env) {
  return process.argv.length === 2 && env.GITHUB_ACTIONS === 'true'
    && env.GITHUB_REPOSITORY?.toLowerCase() === repository.toLowerCase()
    && env.GITHUB_EVENT_NAME === 'workflow_dispatch' && env.GITHUB_REF === 'refs/heads/main'
    && [env.GITHUB_REPOSITORY_OWNER_ID, env.GITHUB_RUN_ID, env.GITHUB_RUN_ATTEMPT]
      .every(value => /^[1-9][0-9]*$/.test(value))
    && ['User', 'Organization'].includes(env.OWNER_TYPE)
    && env.GITHUB_ACTOR && env.GITHUB_OUTPUT && env.GITHUB_TOKEN;
}

// 测试入口只能使用回环端口和合成身份，不继承环境中的凭据。
export function runLoopback(port) {
  if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error('无效端口');
  const origin = `http://127.0.0.1:${port}`;
  return run(origin, origin, {
    GITHUB_REPOSITORY: 'fixture/project', GITHUB_REPOSITORY_OWNER_ID: '321',
    GITHUB_RUN_ID: '123', GITHUB_RUN_ATTEMPT: '1', GITHUB_ACTOR: 'actor',
    GITHUB_TOKEN: 'fake-job-token', OWNER_TYPE: 'User',
  });
}

class Failure extends Error {}
class IdentityFailure extends Failure {}

const sha = bytes => 'sha256:' + createHash('sha256').update(bytes).digest('hex');
const mediaType = 'application/vnd.oci.image.manifest.v1+json';
const config = Buffer.from('{}');
const descriptor = (mediaType, body) => ({ mediaType, digest: sha(body), size: body.length });
// 工单要求的注解净字节数，不含 JSON 字符串的转义和其他清单字段。
const sizesKiB = [16, 64, 256, 1024];

function sample(tag, layer, kib) {
  // 合成文本只用于传输试验，保留末尾换行和模拟签名，不读取私有路径或密钥。
  const start = `StorePath: /nix/store/${'0'.repeat(32)}-proof-${tag}\nFileHash: ${layer.digest}\nFileSize: ${layer.size}\nReferences: `;
  const end = '\nSig: proof:synthetic\n';
  return start + 'r'.repeat(kib * 1024 - Buffer.byteLength(start + end)) + end;
}

async function request(url, headers, method = 'GET', body, expected = 200) {
  // 限制每次请求至 30 秒，失败时仍给清理留出时间。上传和删除禁止自动跳转。
  const response = await fetch(url, {
    method, headers, body, redirect: 'manual', signal: AbortSignal.timeout(30_000),
  });
  if (![expected].flat().includes(response.status)) throw new Failure('服务拒绝 HTTP ' + response.status);
  return response;
}

// 以最大样本的两倍容纳 JSON 封装，分块响应也要在客户端限制内。
async function readBytes(response) {
  const chunks = [];
  let length = 0;
  for await (const chunk of response.body) {
    length += chunk.length;
    if (length > 2 * 1024 * 1024) throw new Failure('客户端限制');
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

async function check(report, key, operation) {
  try {
    await operation();
    report[key] = '通过';
  } catch (error) {
    // 不转发服务端响应、地址、凭据、异常消息或清单字节。
    report[key] = error instanceof Failure ? error.message : '传输故障';
    if (error instanceof IdentityFailure) report.cleanup = '归属不明，保留隔离包';
  }
}

// Packages API 可能滞后，最多再等约四秒。只重读未收敛的列表，不重发删除。
async function observe(read) {
  for (const delay of [0, 250, 1000, 3000]) {
    if (delay) await sleep(delay);
    const result = await read();
    if (result !== undefined) return result;
  }
  throw new IdentityFailure('包状态未确认');
}

async function run(api, registry, env) {
  const owner = env.GITHUB_REPOSITORY.split('/')[0].toLowerCase();
  const name = `nixcache-proof-${env.GITHUB_RUN_ID}-${env.GITHUB_RUN_ATTEMPT}-${randomUUID()}`;
  const type = env.OWNER_TYPE === 'User' ? 'users' : 'orgs';
  const target = `${api}/${type}/${owner}/packages/container/${name}`;
  const headers = { authorization: 'Bearer ' + env.GITHUB_TOKEN, accept: 'application/vnd.github+json' };
  const repo = owner + '/' + name;
  const base = registry + '/v2/' + repo;
  const report = {};
  const archive = Buffer.from('synthetic shared archive ' + name);
  const layer = descriptor('application/vnd.nixcache.nar.v1', archive);
  const old = 'nixcache-nar-' + layer.digest.slice('sha256:'.length);
  const written = new Map();
  const accepted = new Set();
  let auth, packageId, removed = false;

  async function upload(body) {
    const response = await request(base + '/blobs/uploads/', auth, 'POST', undefined, 202);
    // 与 RegistryEndpoint::resolve_location 一致，接受同源绝对地址和根相对地址。
    // 会话不一定包含包名。若出现 OCI 包路径，仍必须属于本轮隔离包。
    const raw = response.headers.get('location');
    if (!raw || !(raw.startsWith(registry + '/') || /^\/(?!\/)/.test(raw))) {
      throw new Failure('上传地址不属于隔离包');
    }
    const location = new URL(raw, registry);
    const path = decodeURIComponent(location.pathname);
    const addressed = path.match(/^\/v2\/(.+)\/(?:blobs|manifests|tags|referrers)(?:\/|$)/);
    if (location.origin !== registry || location.username || location.password || location.hash
      || location.searchParams.has('digest') || (addressed && addressed[1] !== repo)
      || path.includes('/nix-cache/') || path.includes('/manifests/')) {
      throw new Failure('上传地址不属于隔离包');
    }
    // 直接追加摘要，避免重编码服务端的会话参数。
    const put = location.href + (raw.includes('?') ? '&' : '?') + 'digest=' + sha(body);
    await request(put, { ...auth, 'content-type': 'application/octet-stream' }, 'PUT', body, 201);
  }

  async function readManifest(tag, bytes) {
    for (const ref of [tag, sha(bytes)]) {
      const response = await request(base + '/manifests/' + ref, { ...auth, accept: mediaType });
      if (!bytes.equals(await readBytes(response))) throw new Failure('清单字节不一致');
    }
  }

  async function publish(tag, kib) {
    const annotations = {
      'org.opencontainers.image.source': 'https://github.com/' + env.GITHUB_REPOSITORY,
      'org.nixos.nixcache.managed': tag === old ? 'nar-v1' : 'path-proof',
    };
    if (tag !== old) {
      annotations['org.nixos.nixcache.narinfo'] = sample(tag, layer, kib);
      annotations['org.nixos.nixcache.binding'] = 'proof:synthetic';
    }
    const bytes = Buffer.from(JSON.stringify({
      schemaVersion: 2, mediaType, annotations, layers: [layer],
      config: descriptor('application/vnd.oci.image.config.v1+json', config),
    }));
    // 写入响应丢失时仍可凭原始摘要识别本轮样本。
    written.set(tag, bytes);
    await request(base + '/manifests/' + tag, { ...auth, 'content-type': mediaType }, 'PUT', bytes, 201);
    accepted.add(tag);
    await readManifest(tag, bytes);
  }

  async function verifyArchive() {
    let response = await request(base + '/blobs/' + layer.digest, auth, 'GET', undefined, [200, 302, 307]);
    if (response.status !== 200) {
      // 仅正文 GET 允许跳转一次。线上限 GitHub 容器 CDN，回环限模拟服务，不转发令牌。
      const cdn = registry === 'https://ghcr.io' ? 'https://pkg-containers.githubusercontent.com' : registry;
      const location = new URL(response.headers.get('location'), response.url);
      if (location.origin !== cdn || location.username || location.password) throw new Failure('拒绝正文跳转');
      response = await request(location, {});
    }
    if (!archive.equals(await readBytes(response))) throw new Failure('共享正文不一致');
  }

  function verifiedTag(row) {
    const tags = row.metadata?.container?.tags;
    if (!Number.isSafeInteger(row.id) || row.id < 1 || !Array.isArray(tags) || tags.length !== 1
      || !written.has(tags[0]) || sha(written.get(tags[0])) !== row.name) {
      throw new IdentityFailure('未知版本或标签');
    }
    return tags[0];
  }

  async function inventory() {
    const response = await request(target, headers, 'GET', undefined, [200, 404]);
    if (response.status === 404) return;
    const pkg = await response.json();
    if (!Number.isSafeInteger(pkg.id) || pkg.id < 1 || (packageId && packageId !== pkg.id)
      || pkg.name !== name || pkg.package_type !== 'container'
      || pkg.owner?.login?.toLowerCase() !== owner || pkg.owner.type !== env.OWNER_TYPE
      || String(pkg.owner.id) !== env.GITHUB_REPOSITORY_OWNER_ID) throw new IdentityFailure('隔离包身份不符');
    packageId = pkg.id;
    // 最多七份清单，必须在唯一一页列完，拒绝部分列表和重复编号。
    const page = await request(target + '/versions?per_page=100', headers, 'GET', undefined, [200, 404]);
    if (page.status === 404) return;
    const rows = await page.json();
    if (!Array.isArray(rows) || page.headers.get('link')?.includes('rel="next"')) throw new IdentityFailure('版本枚举不完整');
    const ids = new Map(rows.map(row => [verifiedTag(row), row.id]));
    if (ids.size !== rows.length || new Set(ids.values()).size !== rows.length) throw new IdentityFailure('版本不唯一');
    if (!rows.length || rows.length !== pkg.version_count || [...accepted].some(tag => !ids.has(tag))) return;
    if (removed && ids.has(old)) return;
    return ids;
  }

  async function verifyShared() {
    // 用两份独立的小样本，避免长注解被拒绝时无法试验共享正文。
    const paths = ['path-a', 'path-b'];
    for (const tag of paths) await publish(tag, 1);
    await verifyArchive();
    const ids = await observe(inventory);
    if (ids.size !== written.size) throw new IdentityFailure('共享版本不完整');
    const version = target + '/versions/' + ids.get(old);
    const row = await (await request(version, headers)).json();
    if (row.id !== ids.get(old) || verifiedTag(row) !== old) throw new IdentityFailure('旧版编号不符');
    await request(version, headers, 'DELETE', undefined, 204);
    removed = true;
    accepted.delete(old);
    const survivors = await observe(inventory);
    for (const tag of paths) {
      if (survivors.get(tag) !== ids.get(tag)) throw new IdentityFailure('路径版本改变');
      await readManifest(tag, written.get(tag));
    }
    await verifyArchive();
  }

  await check(report, 'setup', async () => {
    const found = await fetch(target, { headers, redirect: 'manual', signal: AbortSignal.timeout(30_000) });
    if (found.ok) throw new Failure('目标已存在');
    if (found.status !== 404) throw new Failure('服务拒绝 HTTP ' + found.status);
    const params = new URLSearchParams({ service: 'ghcr.io', scope: `repository:${repo}:pull,push` });
    const basic = Buffer.from(env.GITHUB_ACTOR + ':' + env.GITHUB_TOKEN).toString('base64');
    const response = await request(registry + '/token?' + params, { authorization: 'Basic ' + basic });
    const { token } = await response.json();
    if (!token) throw new Failure('未取得授权');
    auth = { authorization: 'Bearer ' + token };
    await upload(config);
    await upload(archive);
    await publish(old);
    await observe(inventory);
  });
  if (report.setup === '通过') {
    await check(report, 'shared', verifyShared);
    if (report.cleanup) return report;
    for (const kib of sizesKiB) await check(report, 'k' + kib, () => publish('sample-' + kib, kib));
  }
  if (written.size && !report.cleanup) await check(report, 'cleanup', async () => {
    await observe(inventory);
    await request(target, headers, 'DELETE', undefined, 204);
    await observe(async () => {
      const result = await request(target, headers, 'GET', undefined, [200, 404]);
      if (result.status === 404) return true;
    });
  });
  return report;
}

if (import.meta.main) {
  if (!authorized(process.env)) {
    console.error('拒绝执行隔离试验，请使用本仓库的专用工作流。');
    process.exit(1);
  }
  const report = await run('https://api.github.com', 'https://ghcr.io', process.env);
  for (const [key, result] of Object.entries(report)) {
    console.log(key, result);
    appendFileSync(process.env.GITHUB_OUTPUT, `${key}=${result}\n`);
  }
  if (Object.values(report).some(result => result !== '通过')) process.exitCode = 1;
}
