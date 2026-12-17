// 通过工具和 Worker 的真实安装脚本验证发行清单，测试时用本地响应代替网络下载。
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { execFileSync, spawnSync } from 'node:child_process';
import { cpSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import test from 'node:test';

const project = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const tools = ['nixcache'];
const platforms = { 'linux-x64': 'x86_64-linux', 'linux-arm64': 'aarch64-linux', 'darwin-arm64': 'aarch64-darwin' };
const checksum = bytes => 'sha256-' + createHash('sha256').update(bytes).digest('base64');

test('发行清单只引用三平台的单文件工具和 Worker 核心', t => {
  const directory = mkdtempSync(join(tmpdir(), 'nixcache-release-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const revision = 'f'.repeat(40);
  const repository = 'test-owner/cache-tools';
  const files = join(directory, 'artifacts');
  mkdirSync(files);
  mkdirSync(join(directory, 'nix'));
  const expected = { version: revision, nixcache: {} };
  function artifact(name) {
    writeFileSync(join(files, name), name);
    return {
      url: ['https://github.com', repository, 'releases/download/bin-' + revision, name].join('/'),
      hash: checksum(name),
    };
  }
  for (const system of Object.values(platforms)) expected.nixcache[system] = artifact('nixcache-' + system);
  expected['nixcache-worker'] = artifact('nixcache-worker.tar.gz');
  artifact('ledger-fixture');
  execFileSync(process.execPath, [join(project, 'scripts/release-manifest.mjs'), files], {
    cwd: directory, env: { GITHUB_SHA: revision, GITHUB_REPOSITORY: repository },
  });
  assert.deepEqual(JSON.parse(readFileSync(join(directory, 'nix/binaries.json'))), expected);
});

function fixture(t, platform = 'linux-x64') {
  const directory = mkdtempSync(join(tmpdir(), 'nixcache-installer-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const repository = join(directory, 'repository');
  const installer = join(repository, 'actions/install');
  cpSync(join(project, 'actions/install'), installer, { recursive: true });
  mkdirSync(join(repository, 'nix'));
  const bin = join(directory, 'bin');
  mkdirSync(bin);
  for (const command of ['bash', 'dirname']) {
    const lookup = spawnSync('bash', ['-c', 'command -v "$1"', 'lookup', command], { encoding: 'utf8' });
    assert.equal(lookup.status, 0, lookup.stderr);
    symlinkSync(lookup.stdout.trim(), join(bin, command));
  }
  symlinkSync(process.execPath, join(bin, 'node'));
  const nixLog = join(directory, 'nix-arguments');
  writeFileSync(join(bin, 'nix'), `#!/usr/bin/env bash
printf '%s\\n' "$@" > "$INSTALL_TEST_NIX_LOG"
exit 97
`, { mode: 0o755 });
  const manifest = { version: 'verified-revision' };
  const responses = {};
  for (const tool of tools) {
    manifest[tool] = {};
    for (const system of Object.values(platforms)) {
      const bytes = Buffer.from(`#!/usr/bin/env bash\nprintf '%s\\n' '${tool} ${system}'\n`);
      const url = `https://releases.example.invalid/${tool}-${system}`;
      manifest[tool][system] = { url, hash: checksum(bytes) };
      responses[url] = { body: bytes.toString('base64') };
    }
  }
  const [os, arch] = platform.split('-');
  const network = { os, arch, responses };
  const networkFile = join(directory, 'network.json');
  const requestLog = join(directory, 'requests');
  const hook = join(directory, 'network.mjs');
  writeFileSync(hook, `import { readFileSync, appendFileSync } from 'node:fs';
const fixture = JSON.parse(readFileSync(process.env.INSTALL_TEST_NETWORK, 'utf8'));
Object.defineProperty(process, 'platform', { value: fixture.os });
Object.defineProperty(process, 'arch', { value: fixture.arch });
globalThis.fetch = async url => {
  url = String(url);
  appendFileSync(process.env.INSTALL_TEST_REQUESTS, url + '\\n');
  const response = fixture.responses[url];
  if (!response) throw new Error('测试禁止未声明的网络请求：' + url);
  return new Response(Buffer.from(response.body ?? '', 'base64'), { status: response.status ?? 200 });
};
`);
  const workspace = join(directory, 'workspace');
  mkdirSync(workspace);
  writeFileSync(join(workspace, '.nixcache-version'), 'obsolete-version\n');
  const output = join(directory, 'output');
  const pathFile = join(directory, 'path');
  writeFileSync(output, '');
  writeFileSync(pathFile, '');
  const env = {
    ...process.env, PATH: bin, NODE_OPTIONS: '--import=' + pathToFileURL(hook).href,
    RUNNER_TEMP: join(directory, 'runner'), GITHUB_WORKSPACE: workspace,
    GITHUB_OUTPUT: output, GITHUB_PATH: pathFile,
    INPUT_REPOSITORY: 'ZihanType/nixcache-oci', INPUT_VERSION: '', NIXCACHE_TOOL_VERSION: '',
    INPUT_FORCE: '', FORCE: '', VERSION: 'unrelated-version',
    INSTALL_TEST_NETWORK: networkFile, INSTALL_TEST_REQUESTS: requestLog,
    INSTALL_TEST_NIX_LOG: nixLog,
  };
  function run(command, script, extra) {
    writeFileSync(join(repository, 'nix/binaries.json'), JSON.stringify(manifest));
    writeFileSync(networkFile, JSON.stringify(network));
    return spawnSync(join(bin, command), [join(installer, script)], {
      cwd: workspace, env: { ...env, ...extra }, encoding: 'utf8', timeout: 10000,
    });
  }
  return {
    directory, bin, manifest, network, env,
    run: extra => run('bash', 'install.sh', extra),
    runWorker: extra => run('node', 'install-worker.mjs', extra),
    output: () => readFileSync(output, 'utf8'),
    path: () => readFileSync(pathFile, 'utf8'),
    requests: () => readFileSync(requestLog, 'utf8').trim().split('\n'),
    noNix: () => assert.throws(() => readFileSync(nixLog), { code: 'ENOENT' }),
  };
}

function installed(f, result) {
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(f.output(), /^installed=true$/m);
  const binPath = f.output().match(/^bin-path=(.+)$/m)?.[1];
  assert.ok(binPath);
  assert.equal(f.path(), binPath + '\n');
  return binPath;
}

for (const [platform, system] of Object.entries(platforms)) {
  test(`默认安装直接下载并校验 ${system}，无需 Nix`, t => {
    const f = fixture(t, platform);
    // PATH 中完全没有 Nix，确保默认安装连前置检查也不依赖 Nix。
    rmSync(join(f.bin, 'nix'));
    const binPath = installed(f, f.run());
    for (const tool of tools) {
      const result = spawnSync(join(binPath, tool), [], { env: f.env, encoding: 'utf8' });
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stdout.trim(), `${tool} ${system}`);
    }
    assert.deepEqual(f.requests(), tools.map(tool => f.manifest[tool][system].url));
    f.noNix();
  });
}

test('旧版清单中的 Worker 核心不能与新版工具混用', t => {
  const f = fixture(t);
  delete f.manifest.nixcache;
  f.manifest['nixcache-worker'] = { url: 'https://releases.example.invalid/v3', hash: 'sha256-old' };
  const result = f.runWorker();
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /没有新版 nixcache/);
});

test('Worker 从 Action 所在仓库的根目录读取清单，向调用方工作区安装核心', t => {
  const f = fixture(t);
  const entry = 'build/worker/shim.mjs';
  mkdirSync(join(f.directory, 'build/worker'), { recursive: true });
  writeFileSync(join(f.directory, entry), 'export default {};');
  const archive = execFileSync('tar', ['-czf', '-', '-C', f.directory, 'build']);
  const url = 'https://releases.example.invalid/worker.tar.gz';
  f.manifest['nixcache-worker'] = { url, hash: checksum(archive) };
  f.network.responses[url] = { body: archive.toString('base64') };
  // 解压时需要系统的 tar 和 gzip。
  const result = f.runWorker({ PATH: process.env.PATH, NIXCACHE_WORKER_OUTPUT: 'worker-package' });
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(f.requests(), [url]);
  assert.equal(readFileSync(join(f.env.GITHUB_WORKSPACE, 'worker-package', entry), 'utf8'), 'export default {};');
  assert.ok(f.output().includes(`revision=${f.manifest.version}\n`));
});

test('显式版本和仓库优先于环境版本', t => {
  const f = fixture(t);
  const remote = structuredClone(f.manifest);
  remote.version = 'selected-revision';
  remote['nixcache']['x86_64-linux'].url += '?selected';
  f.network.responses[remote['nixcache']['x86_64-linux'].url] = f.network.responses[f.manifest['nixcache']['x86_64-linux'].url];
  const url = 'https://raw.githubusercontent.com/Other/Tools/release%2Fnext/nix/binaries.json';
  f.network.responses[url] = { body: Buffer.from(JSON.stringify(remote)).toString('base64') };
  installed(f, f.run({ INPUT_REPOSITORY: 'Other/Tools', INPUT_VERSION: 'release/next', NIXCACHE_TOOL_VERSION: 'ignored' }));
  assert.deepEqual(f.requests(), [url, ...tools.map(tool => remote[tool]['x86_64-linux'].url)]);
  f.noNix();
});

test('环境中的专用工具版本仍可显式选择发行清单', t => {
  const f = fixture(t);
  const url = 'https://raw.githubusercontent.com/ZihanType/nixcache-oci/v1.0.0/nix/binaries.json';
  f.network.responses[url] = { body: Buffer.from(JSON.stringify(f.manifest)).toString('base64') };
  installed(f, f.run({ NIXCACHE_TOOL_VERSION: 'v1.0.0' }));
  assert.equal(f.requests()[0], url);
  f.noNix();
});

test('已有工具时跳过安装，也不要求 Nix', t => {
  const f = fixture(t);
  rmSync(join(f.bin, 'nix'));
  for (const tool of tools) writeFileSync(join(f.bin, tool), '#!/usr/bin/env bash\nexit 0\n', { mode: 0o755 });
  const result = f.run();
  assert.equal(result.status, 0, result.stderr);
  assert.equal(f.output(), `installed=false\nbin-path=${f.bin}\n`);
  assert.throws(() => f.requests(), { code: 'ENOENT' });
});

test('force 安装完整的新工具目录', t => {
  const f = fixture(t);
  for (const tool of tools) writeFileSync(join(f.bin, tool), '#!/usr/bin/env bash\nexit 0\n', { mode: 0o755 });
  const binPath = installed(f, f.run({ FORCE: 'true' }));
  assert.notEqual(binPath, f.bin);
  assert.equal(f.requests().length, tools.length);
  f.noNix();
});

for (const failure of ['checksum', 'http']) {
  test(`${failure} 失败不启用未验证的工具，不退回 Nix 构建`, t => {
    const f = fixture(t);
    const url = f.manifest['nixcache']['x86_64-linux'].url;
    f.network.responses[url] = failure === 'checksum' ? { body: Buffer.from('tampered').toString('base64') } : { status: 404 };
    for (const tool of tools) writeFileSync(join(f.bin, tool), '#!/usr/bin/env bash\nexit 0\n', { mode: 0o755 });
    const result = f.run({ INPUT_FORCE: 'true' });
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, failure === 'checksum' ? /SHA-256/ : /404/);
    assert.equal(f.output(), '');
    assert.equal(f.path(), '');
    assert.deepEqual(readdirSync(join(f.env.RUNNER_TEMP, 'nixcache-bin-install')), []);
    for (const tool of tools) assert.equal(readFileSync(join(f.bin, tool), 'utf8'), '#!/usr/bin/env bash\nexit 0\n');
    f.noNix();
  });
}

test('不支持的平台在下载前明确失败', t => {
  const f = fixture(t, 'darwin-x64');
  const result = f.run();
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /darwin.*x64/);
  assert.equal(f.output(), '');
  assert.throws(() => f.requests(), { code: 'ENOENT' });
  f.noNix();
});

for (const invalid of ['missing', 'http', 'hash']) {
  test(`发行清单 ${invalid} 无效时不下载或构建`, t => {
    const f = fixture(t);
    const target = f.manifest['nixcache']['x86_64-linux'];
    if (invalid === 'missing') delete f.manifest['nixcache'];
    if (invalid === 'http') target.url = target.url.replace('https:', 'http:');
    if (invalid === 'hash') target.hash = 'invalid';
    assert.notEqual(f.run().status, 0);
    assert.equal(f.output(), '');
    assert.throws(() => f.requests(), { code: 'ENOENT' });
    f.noNix();
  });
}

test('旧安装模式环境变量不能启用源码构建', t => {
  const f = fixture(t);
  installed(f, f.run({ INPUT_SOURCE: 'source', SOURCE: 'src' }));
  assert.equal(f.requests().length, tools.length);
  f.noNix();
});

test('macOS 匿名 HTTPS 探针仅接受测试路径缺失或 GHCR 拒绝匿名取令牌', () => {
  const workflow = readFileSync(join(project, '.github/workflows/test-installer.yml'), 'utf8');
  const script = workflow.split('用 macOS 系统信任链')[1].split('run: |\n')[1]
    .split(/\n      - /)[0].replace(/^          /gm, '');
  const run = (message, status = 1) => spawnSync('bash', ['-e', '-c', `
    nixcache() {
      if [[ $1 == --version ]]; then echo 'nixcache 4.0.0'; return; fi
      [[ "$*" == 'list --repo example/nixcache-probe-123 --all' ]] || return 2
      echo "$RESPONSE" >&2
      return "$STATUS"
    }
    ${script}
  `], { env: {
    GITHUB_REPOSITORY_OWNER: 'example', GITHUB_RUN_ID: '123', RELEASE_TAG: 'v4.0.0',
    RESPONSE: 'Cache list failed: ' + message, STATUS: String(status),
  } }).status;
  const denied = "Bearer token exchange failed at realm 'https://ghcr.io/token' with HTTP 403 Forbidden";
  assert.equal(run(denied), 0);
  assert.equal(run('Invalid Schema v9 root index: missing global cache index'), 0);
  assert.notEqual(run(denied, 0), 0);
  assert.notEqual(run(denied.replace('ghcr.io', 'example.org')), 0);
  assert.notEqual(run(denied.replace('403 Forbidden', '503 Service Unavailable')), 0);
  assert.notEqual(run('invalid peer certificate'), 0);
  assert.notEqual(run('connection reset'), 0);
});
